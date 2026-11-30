use std::collections::BTreeMap;
use std::sync::Arc;

use dyna_caller::CallerPolicy;
use dyna_ci_core::{
    BoxRecord, CiStore, Clock, GitHubApi, HostProvider, LifecycleBox, Pool, RunnerImageProblem,
    ScalesetClient, SystemClock,
};
use nacho_contracts::services;
use nacho_contracts::timer::{CancelOwnerTimersReq, ScheduleTimerReq};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::github_http::{DynamicGitHubApi, fetch_github_token};
use crate::host::{Host, HostError, call_void, decode, encode};
use crate::manifest::{
    ID, KEY_HOSTS, KEY_REPOS, SERVICE, TICK_INTERVAL_MS, TICK_TIMER_ID, TOPIC_CI_TICK,
};
use crate::podman::PodmanHostProvider;
use crate::scaleset::HelperScalesetClient;
use crate::store::{self, CiRepoConfig, HostCiConfig, MAX_CAS_ATTEMPTS, PluginCiStore};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CiPluginConfig {
    #[serde(default = "default_helper_bin")]
    pub scaleset_helper: String,
    #[serde(default)]
    pub github_api_base: Option<String>,
}

fn default_helper_bin() -> String {
    "dyna-ci-scaleset".to_owned()
}

impl Default for CiPluginConfig {
    fn default() -> Self {
        Self {
            scaleset_helper: default_helper_bin(),
            github_api_base: None,
        }
    }
}

pub(crate) struct CiState {
    pub pool: Arc<Pool>,
    pub github: Arc<DynamicGitHubApi>,
    pub scaleset: Arc<HelperScalesetClient>,
}

impl CiState {
    pub(crate) fn new(host: Arc<dyn Host>, cfg: &CiPluginConfig) -> Self {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let store: Arc<dyn CiStore> = Arc::new(PluginCiStore::new(Arc::clone(&host)));
        let hosts: Arc<dyn HostProvider> = Arc::new(PodmanHostProvider::new(Arc::clone(&host)));
        let github = Arc::new(DynamicGitHubApi::new(
            host,
            Arc::clone(&clock),
            cfg.github_api_base.clone(),
        ));
        let scaleset = Arc::new(HelperScalesetClient::new(cfg.scaleset_helper.clone()));
        let pool = Arc::new(Pool::new(
            store,
            hosts,
            Arc::clone(&github) as Arc<dyn GitHubApi>,
            Arc::clone(&scaleset) as Arc<dyn ScalesetClient>,
            clock,
        ));
        Self {
            pool,
            github,
            scaleset,
        }
    }
}

#[derive(Deserialize)]
struct EnableRepoReq {
    repo: String,
    room: String,
    #[serde(default)]
    max_runners: usize,
    #[serde(default)]
    only_hosts: Vec<String>,
}

#[derive(Deserialize)]
struct DisableRepoReq {
    repo: String,
}

#[derive(Deserialize)]
struct SetHostCiReq {
    host_id: String,
    ci_enabled: bool,
    #[serde(default = "default_scale")]
    ci_scale: i32,
}

fn default_scale() -> i32 {
    1
}

#[derive(Deserialize)]
struct HoldHostReq {
    host_id: String,
}

#[derive(Serialize)]
struct StatusRes {
    runners: Vec<BoxRecord>,
    waiting: Vec<LifecycleBox>,
    problems: BTreeMap<String, Vec<RunnerImageProblem>>,
}

pub(crate) struct CallMeta<'a> {
    pub caller: Option<&'a str>,
    pub service: &'a str,
    pub method: &'a str,
}

pub(crate) fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow_methods(
            &["enable_repo", "disable_repo", "set_host_ci", "tick"],
            &["dyna.owner", "dyna.ui", "dyna.rooms", ID],
        )
        .allow(
            "hold_host",
            &["dyna.owner", "dyna.ui", "dyna.rooms", "dyna.nodes", ID],
        )
        .allow_any("list_repos")
        .allow_any("list_hosts")
        .allow_any("status")
        .allow_any("problems")
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    state: &CiState,
    host: &H,
    meta: CallMeta<'_>,
    input: Value,
) -> Result<Value, HostError> {
    if meta.service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {}.{}", meta.service, meta.method),
        ));
    }
    caller_policy()
        .check(meta.caller, meta.method)
        .map_err(|err| HostError::new("forbidden", err.to_string()))?;
    match meta.method {
        "enable_repo" | "disable_repo" | "set_host_ci" | "hold_host" | "tick" => {
            dispatch_privileged(state, host, meta.method, input).await
        }
        "list_repos" => {
            let (repos, _) = store::load_repos(host).await?;
            encode(&json!({ "repos": repos.into_values().collect::<Vec<_>>() }))
        }
        "list_hosts" => {
            let (hosts, _) = store::load_hosts(host).await?;
            encode(&json!({ "hosts": hosts }))
        }
        "status" => {
            let (runners, waiting) = state.pool.runners();
            let problems = state.pool.problems();
            encode(&StatusRes {
                runners,
                waiting,
                problems,
            })
        }
        "problems" => encode(&json!({ "problems": state.pool.problems() })),
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported call {}.{}", meta.service, meta.method),
        )),
    }
}

async fn dispatch_privileged<H: Host + ?Sized>(
    state: &CiState,
    host: &H,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "enable_repo" => encode(&enable_repo(host, decode(input)?).await?),
        "disable_repo" => encode(&disable_repo(host, decode(input)?).await?),
        "set_host_ci" => encode(&set_host_ci(host, decode(input)?).await?),
        "hold_host" => hold_host(state, decode(input)?).await,
        "tick" => {
            state
                .pool
                .tick()
                .await
                .map_err(|e| HostError::new("tick_failed", e.to_string()))?;
            Ok(json!({ "ok": true }))
        }
        _ => Err(HostError::new("unknown_method", format!("unknown method {method}"))),
    }
}

async fn enable_repo<H: Host + ?Sized>(
    host: &H,
    req: EnableRepoReq,
) -> Result<CiRepoConfig, HostError> {
    if req.repo.trim().is_empty() || !req.repo.contains('/') || req.room.trim().is_empty() {
        return Err(HostError::new(
            "invalid_request",
            "repo (owner/name) and room are required",
        ));
    }
    let cfg = CiRepoConfig {
        repo: req.repo,
        room: req.room,
        max_runners: req.max_runners,
        only_hosts: req.only_hosts,
    };
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut repos, ver) = store::load_repos(host).await?;
        repos.insert(cfg.repo.clone(), cfg.clone());
        if store::cas_put(host, KEY_REPOS, &repos, ver).await? {
            return Ok(cfg);
        }
    }
    Err(store::cas_exhausted("enable_repo"))
}

async fn disable_repo<H: Host + ?Sized>(host: &H, req: DisableRepoReq) -> Result<Value, HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut repos, ver) = store::load_repos(host).await?;
        let removed = repos.remove(&req.repo).is_some();
        if !removed {
            return Ok(json!({ "removed": false }));
        }
        if store::cas_put(host, KEY_REPOS, &repos, ver).await? {
            return Ok(json!({ "removed": true }));
        }
    }
    Err(store::cas_exhausted("disable_repo"))
}

async fn set_host_ci<H: Host + ?Sized>(
    host: &H,
    req: SetHostCiReq,
) -> Result<HostCiConfig, HostError> {
    if req.host_id.trim().is_empty() {
        return Err(HostError::new("invalid_request", "host_id is required"));
    }
    if !(1..=4).contains(&req.ci_scale) {
        return Err(HostError::new(
            "invalid_request",
            "ci_scale must be between 1 and 4",
        ));
    }
    let cfg = HostCiConfig {
        ci_enabled: req.ci_enabled,
        ci_scale: req.ci_scale,
    };
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut hosts, ver) = store::load_hosts(host).await?;
        hosts.insert(req.host_id.clone(), cfg.clone());
        if store::cas_put(host, KEY_HOSTS, &hosts, ver).await? {
            return Ok(cfg);
        }
    }
    Err(store::cas_exhausted("set_host_ci"))
}

async fn hold_host(state: &CiState, req: HoldHostReq) -> Result<Value, HostError> {
    match state.pool.hold(&req.host_id, || Ok(())).await {
        Ok(()) => Ok(json!({ "can_drain": true, "held": [] })),
        Err(dyna_ci_core::CiError::HostHeld(err)) => Ok(json!({
            "can_drain": false,
            "held": err.held,
        })),
        Err(err) => Err(HostError::new("hold_failed", err.to_string())),
    }
}

pub(crate) async fn refresh_credentials<H: Host + ?Sized>(state: &CiState, host: &H) {
    let token = fetch_github_token(host).await.unwrap_or_default();
    state.github.set_token(token.clone());
    state.scaleset.set_token(token).await;
}

pub(crate) async fn schedule_tick<H: Host + ?Sized>(host: &H) {
    let req = ScheduleTimerReq {
        timer_id: Some(TICK_TIMER_ID.to_owned()),
        delay_ms: TICK_INTERVAL_MS,
        topic: TOPIC_CI_TICK.to_owned(),
        payload: json!({}),
        owner_plugin_id: ID.to_owned(),
    };
    let _ = call_void(host, services::TIMER, "schedule", &req).await;
}

pub(crate) async fn cancel_timers<H: Host + ?Sized>(host: &H) {
    let req = CancelOwnerTimersReq {
        owner_plugin_id: ID.to_owned(),
    };
    let _ = call_void(host, services::TIMER, "cancel_owner", &req).await;
}
