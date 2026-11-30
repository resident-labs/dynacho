use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

use crate::admission::{admit_runner, runner_hosts};
use crate::pool_build::{
    RETRY_AFTER_SECS, free_slot, layer_id, runner_box, runner_request, wait_id, waits_for_room,
};
use crate::traits::{
    CiError, CiStore, Clock, GitHubApi, HostDriver, HostProvider, HostTelemetry, LayerProvider,
    ScaleCallback, ScalesetClient,
};
use crate::types::{
    BoxRecord, BoxState, CiRepo, EgressState, HostHealth, HostInfo, HostState, LifecycleBox,
    NAME_PREFIX, PendingReason, PoolNode, RUNNER_IMAGE, RUNNER_SLOTS, Runner, RunnerImageProblem,
    RunnerLayer, RunnerSpec, SIZES, ScaleSetKey, ServicePendingReason, ServiceRecord, ServiceState,
    box_size, set_name,
};

pub const LEASE_FOR_SECS: i64 = 15 * 60;
pub const LEASE_EVERY_SECS: i64 = 5 * 60;
pub const REAP_EVERY_SECS: i64 = 60 * 60;
pub const DEFAULT_SURVEY_LIMIT: Duration = Duration::from_secs(60);

struct Listening {
    polled: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    err: Arc<StdMutex<Option<CiError>>>,
    cancel: watch::Sender<bool>,
    handle: Option<JoinHandle<()>>,
    leaving: bool,
}

#[derive(Default)]
pub(crate) struct PoolState {
    pub clean: Option<BTreeSet<String>>,
    pub ci_clean: BTreeSet<String>,
    listeners: BTreeMap<ScaleSetKey, Listening>,
    pub images: BTreeMap<(String, String), String>,
    pub fell_back: BTreeMap<(String, String), i64>,
    pub failed: BTreeMap<(String, String), i64>,
    pub pruned: BTreeMap<String, String>,
    pub building: BTreeSet<String>,
    pub build_tasks: Vec<JoinHandle<()>>,
    retry: BTreeMap<String, i64>,
    leased: BTreeMap<String, i64>,
    broken: BTreeSet<ScaleSetKey>,
    reaped: BTreeMap<String, i64>,
}

#[derive(Default)]
pub(crate) struct ShownState {
    pub placed: Vec<BoxRecord>,
    pub problems: BTreeMap<String, BTreeMap<String, RunnerImageProblem>>,
    pub unreadable: BTreeMap<String, String>,
    pub ci_hosts: Vec<String>,
    pub waiting: BTreeMap<ScaleSetKey, Vec<LifecycleBox>>,
}

pub(crate) struct Survey {
    pub repos: BTreeMap<String, CiRepo>,
    pub layers: BTreeMap<String, RunnerLayer>,
    pub hosts: BTreeMap<String, SurveyedHost>,
    pub boxes: Vec<BoxRecord>,
    pub rows: Vec<LifecycleBox>,
    pub services: Vec<ServiceRecord>,
    pub pools: Vec<PoolNode>,
    pub nodes: BTreeMap<String, usize>,
    pub failures: Vec<CiError>,
}

pub(crate) struct SurveyedHost {
    pub host: HostInfo,
    pub driver: Arc<dyn HostDriver>,
    pub runners: Vec<Runner>,
    pub egress: EgressState,
}

enum StartError {
    Jit,
    Host,
}

struct StartSpec<'a> {
    key: &'a ScaleSetKey,
    size: crate::types::BoxSize,
    layer: Option<&'a RunnerLayer>,
}

struct PlaceTarget<'a> {
    key: &'a ScaleSetKey,
    assigned: usize,
}

struct AdmitCtx<'a> {
    held: &'a BTreeMap<String, usize>,
    boxes: &'a [BoxRecord],
    repo: &'a CiRepo,
    size: crate::types::BoxSize,
    layer: Option<&'a RunnerLayer>,
}

struct SpareCtx<'a> {
    held: &'a mut BTreeMap<String, usize>,
    boxes: &'a mut Vec<BoxRecord>,
    repo: &'a CiRepo,
    size: crate::types::BoxSize,
    layer: Option<&'a RunnerLayer>,
    running: usize,
    allowed: usize,
}

pub struct Pool {
    pub(crate) store: Arc<dyn CiStore>,
    pub(crate) hosts: Arc<dyn HostProvider>,
    pub(crate) github: Arc<dyn GitHubApi>,
    pub(crate) sets: Arc<dyn ScalesetClient>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) telemetry: Option<Arc<dyn HostTelemetry>>,
    pub(crate) layers: Option<Arc<dyn LayerProvider>>,
    pub layer_limit: Option<Duration>,
    pub survey_limit: Option<Duration>,
    runner_seq: AtomicU64,
    pub(crate) mu: Mutex<PoolState>,
    pub(crate) shown: StdMutex<ShownState>,
}

impl Pool {
    pub fn new(
        store: Arc<dyn CiStore>,
        hosts: Arc<dyn HostProvider>,
        github: Arc<dyn GitHubApi>,
        sets: Arc<dyn ScalesetClient>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            store,
            hosts,
            github,
            sets,
            clock,
            telemetry: None,
            layers: None,
            layer_limit: None,
            survey_limit: None,
            runner_seq: AtomicU64::new(1),
            mu: Mutex::new(PoolState::default()),
            shown: StdMutex::new(ShownState::default()),
        }
    }

    pub fn with_telemetry(mut self, telemetry: Arc<dyn HostTelemetry>) -> Self {
        self.telemetry = Some(telemetry);
        self
    }

    pub fn with_layers(mut self, layers: Arc<dyn LayerProvider>) -> Self {
        self.layers = Some(layers);
        self
    }

    #[cfg(test)]
    pub(crate) fn clone_with_limits(
        &self,
        layer_limit: Option<Duration>,
        survey_limit: Option<Duration>,
    ) -> Self {
        Self {
            store: Arc::clone(&self.store),
            hosts: Arc::clone(&self.hosts),
            github: Arc::clone(&self.github),
            sets: Arc::clone(&self.sets),
            clock: Arc::clone(&self.clock),
            telemetry: self.telemetry.clone(),
            layers: self.layers.clone(),
            layer_limit,
            survey_limit,
            runner_seq: AtomicU64::new(1),
            mu: Mutex::new(PoolState::default()),
            shown: StdMutex::new(ShownState::default()),
        }
    }

    pub fn problems(&self) -> BTreeMap<String, Vec<RunnerImageProblem>> {
        let shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: BTreeMap<String, Vec<RunnerImageProblem>> = BTreeMap::new();
        for (host, rooms) in &shown.problems {
            out.entry(host.clone())
                .or_default()
                .extend(rooms.values().cloned());
        }
        for host in &shown.ci_hosts {
            for (room, reason) in &shown.unreadable {
                out.entry(host.clone()).or_default().push(RunnerImageProblem {
                    room: room.clone(),
                    image: String::new(),
                    reason: format!("the image could not be read: {reason}"),
                });
            }
        }
        for list in out.values_mut() {
            list.sort_by(|a, b| a.room.cmp(&b.room));
        }
        out
    }

    pub async fn run(
        self: &Arc<Self>,
        mut cancel: watch::Receiver<bool>,
        mut ticks: mpsc::Receiver<()>,
    ) -> bool {
        let mut stopped_no_cred = false;
        loop {
            if *cancel.borrow() {
                break;
            }
            if let Err(CiError::NoGitHubCredential) = self.tick().await {
                stopped_no_cred = true;
                break;
            }
            tokio::select! {
                _ = cancel.changed() => break,
                tick = ticks.recv() => {
                    if tick.is_none() {
                        break;
                    }
                }
            }
        }
        self.shutdown().await;
        stopped_no_cred
    }

    pub async fn shutdown(&self) {
        let (listeners, builds) = {
            let mut st = self.mu.lock().await;
            let mut l_handles = Vec::new();
            for l in st.listeners.values_mut() {
                let _ = l.cancel.send(true);
                if let Some(h) = l.handle.take() {
                    l_handles.push(h);
                }
            }
            let b_handles = std::mem::take(&mut st.build_tasks);
            (l_handles, b_handles)
        };
        for h in listeners {
            let _ = h.await;
        }
        for h in builds {
            let _ = h.await;
        }
    }

    pub async fn wait_builds(&self) {
        let handles = {
            let mut st = self.mu.lock().await;
            std::mem::take(&mut st.build_tasks)
        };
        for h in handles {
            let _ = h.await;
        }
    }

    pub async fn tick(self: &Arc<Self>) -> Result<(), CiError> {
        let mut st = self.mu.lock().await;
        let repos = self.store.ci_repos().await?;
        let wanted = wanted_scale_sets(&repos);
        let mut failures = self.steer(&mut st, &wanted).await;
        self.spawn_missing_listeners(&mut st, &wanted);
        if self.can_skip_clean_tick(&st, &repos).await? {
            return first_error(failures);
        }
        st.clean = None;
        let mut view = self.survey(&mut st, false).await?;
        failures.extend(std::mem::take(&mut view.failures));
        self.tick_after_survey(&mut st, &mut view, &mut failures).await;
        first_error(failures)
    }

    async fn can_skip_clean_tick(
        &self,
        st: &PoolState,
        repos: &[CiRepo],
    ) -> Result<bool, CiError> {
        if !repos.is_empty() {
            return Ok(false);
        }
        let Some(ref clean) = st.clean else {
            return Ok(false);
        };
        let hosts = self.store.hosts().await?;
        Ok(!hosts
            .iter()
            .any(|h| h.state == HostState::Ready && !clean.contains(&h.name)))
    }

    async fn tick_after_survey(
        self: &Arc<Self>,
        st: &mut PoolState,
        view: &mut Survey,
        failures: &mut Vec<CiError>,
    ) {
        let host_list: Vec<HostInfo> = view.hosts.values().map(|h| h.host.clone()).collect();
        for (repo_name, row) in &view.repos {
            if let Err(err) = self.renew(st, repo_name, &host_list, &row.only).await {
                failures.push(err);
            }
        }
        self.prune_removed_layers(st, view);
        for host in view.hosts.values() {
            self.spawn_build_ahead(st, host, &view.layers);
        }
        let mut alive: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let repo_names: BTreeSet<String> = view.repos.keys().cloned().collect();
        for host in view.hosts.values_mut() {
            if let Err(err) = self.sweep(st, host, &repo_names, &mut alive).await {
                failures.push(err);
            }
        }
        self.reap_all(st, &view.repos, &alive, failures).await;
        let held = view.hosts.values().any(|h| !h.runners.is_empty());
        if view.repos.is_empty() && failures.is_empty() && !held {
            st.clean = Some(host_list.into_iter().map(|h| h.name).collect());
        }
    }

    pub async fn scale(self: &Arc<Self>, key: ScaleSetKey, assigned: usize) -> usize {
        let mut st = self.mu.lock().await;
        let Ok(mut view) = self.survey(&mut st, true).await else {
            return 0;
        };
        if let Some(l) = st.listeners.get(&key) {
            l.polled.store(true, Ordering::SeqCst);
        }
        st.broken.remove(&key);
        self.place(&mut st, &key, assigned, &mut view).await
    }

    async fn steer(&self, st: &mut PoolState, wanted: &BTreeSet<ScaleSetKey>) -> Vec<CiError> {
        let mut failures = Vec::new();
        let existing_keys: Vec<ScaleSetKey> = st.listeners.keys().cloned().collect();
        for key in existing_keys {
            let finished = st
                .listeners
                .get(&key)
                .is_some_and(|l| l.done.load(Ordering::SeqCst));
            let is_wanted = wanted.contains(&key);
            let leaving = st.listeners.get(&key).is_some_and(|l| l.leaving);
            if !finished && !is_wanted {
                if let Some(l) = st.listeners.get_mut(&key) {
                    let _ = l.cancel.send(true);
                    l.leaving = true;
                }
            } else if finished && (leaving || !is_wanted) {
                if let Err(err) = self.sets.delete(&key.repo, &set_name(key.size)).await {
                    failures.push(err);
                    continue;
                }
                self.record_waiting(key.clone(), Vec::new());
                st.listeners.remove(&key);
            } else if finished {
                if let Some(l) = st.listeners.remove(&key)
                    && let Some(err) = l.err.lock().unwrap_or_else(|e| e.into_inner()).take()
                {
                    failures.push(err);
                }
                st.broken.insert(key);
            }
        }
        failures
    }

    pub(crate) fn spawn_missing_listeners(
        self: &Arc<Self>,
        st: &mut PoolState,
        wanted: &BTreeSet<ScaleSetKey>,
    ) {
        for key in wanted {
            if st.listeners.contains_key(key) {
                continue;
            }
            let (cancel_tx, cancel_rx) = watch::channel(false);
            let polled = Arc::new(AtomicBool::new(!st.broken.contains(key)));
            let done = Arc::new(AtomicBool::new(false));
            let err_slot = Arc::new(StdMutex::new(None));
            let pool = Arc::clone(self);
            let k = key.clone();
            let done_c = Arc::clone(&done);
            let err_c = Arc::clone(&err_slot);
            let handle = tokio::spawn(async move {
                let cb_pool = Arc::clone(&pool);
                let cb_key = k.clone();
                let cb: ScaleCallback = Arc::new(move |assigned| {
                    let p = Arc::clone(&cb_pool);
                    let key = cb_key.clone();
                    Box::pin(async move { p.scale(key, assigned).await })
                });
                let res = pool
                    .sets
                    .listen(&k.repo, &set_name(k.size), cancel_rx, cb)
                    .await;
                if let Err(err) = res {
                    *err_c.lock().unwrap_or_else(|e| e.into_inner()) = Some(err);
                }
                done_c.store(true, Ordering::SeqCst);
            });
            st.listeners.insert(
                key.clone(),
                Listening {
                    polled,
                    done,
                    err: err_slot,
                    cancel: cancel_tx,
                    handle: Some(handle),
                    leaving: false,
                },
            );
        }
    }

    fn prune_removed_layers(&self, st: &mut PoolState, view: &Survey) {
        let current_ids: BTreeSet<&str> = view.layers.values().map(|l| l.id.as_str()).collect();
        let current_rooms: BTreeSet<&str> = view.layers.values().map(|l| l.room.as_str()).collect();
        st.fell_back
            .retain(|(_, lid), _| lid.is_empty() || current_ids.contains(lid.as_str()));
        st.failed
            .retain(|(_, lid), _| lid.is_empty() || current_ids.contains(lid.as_str()));
        st.images
            .retain(|(_, lid), _| lid.is_empty() || current_ids.contains(lid.as_str()));
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        for rooms in shown.problems.values_mut() {
            rooms.retain(|room, _| current_rooms.contains(room.as_str()));
        }
        shown.ci_hosts = view
            .hosts
            .values()
            .filter(|h| h.host.ci)
            .map(|h| h.host.name.clone())
            .collect();
    }

    async fn survey(&self, st: &mut PoolState, skip_degraded: bool) -> Result<Survey, CiError> {
        let repos_vec = self.store.ci_repos().await?;
        let mut repos = BTreeMap::new();
        let mut layers = BTreeMap::new();
        let mut unreadable = BTreeMap::new();
        for repo in &repos_vec {
            repos.insert(repo.repo.clone(), repo.clone());
            if let Some(provider) = self.layers.as_deref() {
                match provider.layer_id(&repo.room) {
                    Ok(id) if !id.is_empty() => {
                        layers.insert(
                            repo.repo.clone(),
                            RunnerLayer {
                                room: repo.room.clone(),
                                id,
                                context: Vec::new(),
                            },
                        );
                    }
                    Ok(_) => {}
                    Err(err) => {
                        unreadable.insert(repo.room.clone(), err.to_string());
                    }
                }
            }
        }
        if self.layers.is_some() {
            self.shown.lock().unwrap_or_else(|e| e.into_inner()).unreadable = unreadable;
        }
        let hosts = self.store.hosts().await?;
        let rows = self.store.lifecycle_boxes().await?;
        let services = self.store.services("").await?;
        let pools = self.store.pools().await?;
        let boxes: Vec<BoxRecord> = rows.iter().map(|r| r.record.clone()).collect();
        let reclaim = should_reclaim(&repos, &rows, &services);
        let configured: Vec<String> = repos_vec.iter().map(|r| r.repo.clone()).collect();
        let (to_probe, mut unanswered, nodes) =
            self.select_probe_hosts(st, hosts, skip_degraded, reclaim);
        let (surveyed_hosts, failures, failed_names) =
            self.probe_hosts_concurrent(st, to_probe, reclaim, &configured).await;
        unanswered.extend(failed_names);
        self.publish_placed(&surveyed_hosts, &unanswered).await;
        Ok(Survey {
            repos,
            layers,
            hosts: surveyed_hosts,
            boxes,
            rows,
            services,
            pools,
            nodes,
            failures,
        })
    }

    fn select_probe_hosts(
        &self,
        st: &PoolState,
        hosts: Vec<HostInfo>,
        skip_degraded: bool,
        reclaim: bool,
    ) -> (Vec<HostInfo>, BTreeSet<String>, BTreeMap<String, usize>) {
        let has_placed: BTreeSet<String> = self
            .shown
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .placed
            .iter()
            .map(|b| b.host.clone())
            .collect();
        let mut to_probe = Vec::new();
        let mut unanswered = BTreeSet::new();
        let mut nodes: BTreeMap<String, usize> = BTreeMap::new();
        for mut host in hosts {
            if !host.pool.is_empty() {
                *nodes.entry(host.pool.clone()).or_insert(0) += 1;
            }
            if let Some(tel) = self.telemetry.as_deref()
                && let Some(health) = tel.health(&host.name)
            {
                host.health = health;
            }
            if host.state != HostState::Ready {
                continue;
            }
            if skip_degraded
                && host.health == HostHealth::Degraded
                && !has_placed.contains(&host.name)
            {
                unanswered.insert(host.name);
                continue;
            }
            if !host.ci && st.ci_clean.contains(&host.name) && !reclaim {
                continue;
            }
            if let Some(tel) = self.telemetry.as_deref() {
                if let Some(mem) = tel.memory_used(&host.name) {
                    host.mem_used = mem;
                }
                if let Some(cpu) = tel.cpu_used(&host.name) {
                    host.cpu_used = Some(cpu);
                }
            }
            to_probe.push(host);
        }
        (to_probe, unanswered, nodes)
    }

    async fn probe_hosts_concurrent(
        &self,
        st: &mut PoolState,
        to_probe: Vec<HostInfo>,
        reclaim: bool,
        configured: &[String],
    ) -> (BTreeMap<String, SurveyedHost>, Vec<CiError>, Vec<String>) {
        let limit = self.survey_limit.unwrap_or(DEFAULT_SURVEY_LIMIT);
        let mut set = JoinSet::new();
        for host in to_probe {
            let provider = Arc::clone(&self.hosts);
            let repos = configured.to_vec();
            set.spawn(async move {
                let name = host.name.clone();
                let res = timeout(limit, async {
                    let driver = provider.driver(&name).await?;
                    let (runners, egress) = driver.list_runners(reclaim, repos).await?;
                    Ok::<_, CiError>((driver, runners, egress))
                })
                .await;
                (host, res)
            });
        }
        let mut acc = ProbeAcc::default();
        while let Some(joined) = set.join_next().await {
            let Ok((host, outcome)) = joined else {
                continue;
            };
            record_probe_outcome(st, host, outcome, &mut acc);
        }
        (acc.surveyed, acc.failures, acc.failed_names)
    }

    async fn publish_placed(
        &self,
        surveyed: &BTreeMap<String, SurveyedHost>,
        unanswered: &BTreeSet<String>,
    ) {
        let _guard = self.store.lock_admission().await;
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        shown.placed.retain(|b| unanswered.contains(&b.host));
        for host in surveyed.values() {
            for r in &host.runners {
                if r.running {
                    shown
                        .placed
                        .push(runner_box(&r.name, &host.host.name, r.size));
                }
            }
        }
    }

    async fn place(
        &self,
        st: &mut PoolState,
        key: &ScaleSetKey,
        assigned: usize,
        view: &mut Survey,
    ) -> usize {
        let Some(repo) = view.repos.get(&key.repo).cloned() else {
            self.record_waiting(key.clone(), Vec::new());
            return 0;
        };
        let size = box_size(key.size);
        let (mut boxes, mut held, running, others) = collect_running(view, key);
        let allowed = if repo.max > 0 {
            repo.max.saturating_sub(others)
        } else {
            view.hosts.len() * RUNNER_SLOTS
        };
        let layer = view.layers.get(&key.repo).cloned();
        let mut spare = SpareCtx {
            held: &mut held,
            boxes: &mut boxes,
            repo: &repo,
            size,
            layer: layer.as_ref(),
            running,
            allowed,
        };
        let target = PlaceTarget { key, assigned };
        let waiting = self.place_assigned(st, target, view, &mut spare).await;
        self.record_waiting(key.clone(), waiting);
        self.spare_capacity(st, view, &mut spare)
    }

    async fn place_assigned(
        &self,
        st: &mut PoolState,
        place: PlaceTarget<'_>,
        view: &mut Survey,
        ctx: &mut SpareCtx<'_>,
    ) -> Vec<LifecycleBox> {
        let mut waiting = Vec::new();
        let mut job = ctx.running;
        let target = place.assigned.min(ctx.allowed);
        while job < target {
            let id = wait_id(place.key, job - ctx.running);
            let admit_ctx = AdmitCtx {
                held: ctx.held,
                boxes: ctx.boxes,
                repo: ctx.repo,
                size: ctx.size,
                layer: ctx.layer,
            };
            let host = self.admit_for_job(st, view, &admit_ctx, &id);
            if host.is_empty() {
                waiting.push(LifecycleBox {
                    record: runner_request(id, &ctx.repo.room, ctx.size),
                    want_run: true,
                    only: ctx.repo.only.clone(),
                });
                job += 1;
                continue;
            }
            if st.building.contains(&host) {
                break;
            }
            let Some(surveyed) = view.hosts.get_mut(&host) else {
                break;
            };
            let spec = StartSpec {
                key: place.key,
                size: ctx.size,
                layer: ctx.layer,
            };
            match self.start_runner_on(st, surveyed, spec).await {
                Ok(name) => {
                    ctx.boxes.push(runner_box(&name, &host, ctx.size));
                    *ctx.held.entry(host).or_insert(0) += 1;
                    ctx.running += 1;
                    job += 1;
                }
                Err(StartError::Jit) => break,
                Err(StartError::Host) => {
                    st.retry.insert(host, self.clock.now_secs() + RETRY_AFTER_SECS);
                }
            }
        }
        waiting
    }

    fn spare_capacity(&self, st: &PoolState, view: &Survey, ctx: &mut SpareCtx<'_>) -> usize {
        let mut capacity = ctx.running;
        while capacity < ctx.allowed {
            let id = format!("{NAME_PREFIX}spare");
            let admit_ctx = AdmitCtx {
                held: ctx.held,
                boxes: ctx.boxes,
                repo: ctx.repo,
                size: ctx.size,
                layer: ctx.layer,
            };
            let host = self.admit_for_job(st, view, &admit_ctx, &id);
            if host.is_empty() {
                break;
            }
            ctx.boxes.push(runner_box(
                &format!("{NAME_PREFIX}spare-{capacity}"),
                &host,
                ctx.size,
            ));
            *ctx.held.entry(host).or_insert(0) += 1;
            capacity += 1;
        }
        for pool in &view.pools {
            if ctx.repo.only.iter().any(|o| o == &pool.name) {
                let used = view.nodes.get(&pool.name).copied().unwrap_or(0);
                capacity += pool.max.saturating_sub(used);
            }
        }
        capacity.min(ctx.allowed)
    }

    fn admit_for_job(
        &self,
        st: &PoolState,
        view: &Survey,
        ctx: &AdmitCtx<'_>,
        id: &str,
    ) -> String {
        let now = self.clock.now_secs();
        let all_hosts: Vec<HostInfo> = view.hosts.values().map(|h| h.host.clone()).collect();
        let open: Vec<HostInfo> = runner_hosts(&all_hosts)
            .into_iter()
            .filter(|h| {
                ctx.held.get(&h.name).copied().unwrap_or(0) < RUNNER_SLOTS
                    && st.retry.get(&h.name).is_none_or(|&at| now >= at)
                    && view
                        .hosts
                        .get(&h.name)
                        .is_none_or(|sh| !waits_for_room(&sh.host, view))
            })
            .collect();
        let ready: Vec<HostInfo> = open
            .iter()
            .filter(|h| !st.image_for(&h.name, ctx.layer).is_empty())
            .cloned()
            .collect();
        admit_runner(
            &open,
            &ready,
            ctx.boxes,
            &runner_request(id.to_owned(), &ctx.repo.room, ctx.size),
            &ctx.repo.only,
        )
        .host
    }

    async fn start_runner_on(
        &self,
        st: &mut PoolState,
        host: &mut SurveyedHost,
        start: StartSpec<'_>,
    ) -> Result<String, StartError> {
        st.ci_clean.remove(&host.host.name);
        let image = self
            .prepare(st, host, start.layer)
            .await
            .map_err(|_| StartError::Host)?;
        let slot = free_slot(&host.runners).map_err(|_| StartError::Host)?;
        let seq = self.runner_seq.fetch_add(1, Ordering::Relaxed);
        let name = format!("{NAME_PREFIX}{}-{seq:08x}", host.host.name);
        let assigned = if host.host.assigned_box.is_empty() {
            None
        } else {
            Some(host.host.assigned_box.as_str())
        };
        self.claim(runner_box(&name, &host.host.name, start.size), assigned)
            .await
            .map_err(|_| StartError::Host)?;
        let (id, config) = self
            .sets
            .jit(&start.key.repo, &set_name(start.key.size), &name)
            .await
            .map_err(|_| StartError::Jit)?;
        let spec = RunnerSpec {
            name: name.clone(),
            image,
            config,
            repo: start.key.repo.clone(),
            id,
            slot,
            size: start.size,
        };
        if host.driver.start_runner(spec).await.is_err() {
            st.images
                .remove(&(host.host.name.clone(), layer_id(start.layer)));
            let _ = self.github.delete_runner(&start.key.repo, id).await;
            return Err(StartError::Host);
        }
        host.runners.push(Runner {
            name: name.clone(),
            repo: start.key.repo.clone(),
            id,
            slot,
            size: start.size,
            running: true,
        });
        Ok(name)
    }

    async fn sweep(
        &self,
        st: &mut PoolState,
        host: &mut SurveyedHost,
        repos: &BTreeSet<String>,
        alive: &mut BTreeMap<String, BTreeSet<String>>,
    ) -> Result<(), CiError> {
        let mut serving = false;
        let runners = host.runners.clone();
        for runner in runners {
            if !repos.contains(&runner.repo) {
                host.driver.remove_runner(&runner.name).await?;
                self.github.delete_runner(&runner.repo, runner.id).await?;
                continue;
            }
            if !runner.running {
                host.driver.remove_runner(&runner.name).await?;
                continue;
            }
            alive
                .entry(runner.repo.clone())
                .or_default()
                .insert(runner.name.clone());
            serving = true;
        }
        let drop_egress = !serving
            && host.egress != EgressState::Absent
            && (host.egress != EgressState::Current || !host.host.ci || repos.is_empty());
        if drop_egress {
            host.driver.remove_egress().await?;
            host.egress = EgressState::Absent;
        }
        if !serving && host.egress == EgressState::Absent {
            st.ci_clean.insert(host.host.name.clone());
        }
        if serving && matches!(host.egress, EgressState::Absent | EgressState::Stopped) {
            let _ = self.prepare(st, host, None).await?;
        }
        Ok(())
    }

    async fn renew(
        &self,
        st: &mut PoolState,
        repo: &str,
        hosts: &[HostInfo],
        only: &[String],
    ) -> Result<(), CiError> {
        let now = self.clock.now_secs();
        if st.leased.get(repo).is_some_and(|&next| now < next) {
            return Ok(());
        }
        let listening = st.listeners.iter().any(|(k, l)| {
            k.repo == repo && !l.done.load(Ordering::SeqCst) && l.polled.load(Ordering::SeqCst)
        });
        let has_host = hosts.iter().any(|h| {
            let target = if h.pool.is_empty() {
                h.name.as_str()
            } else {
                h.pool.as_str()
            };
            h.ci && h.assigned_box.is_empty() && (only.is_empty() || only.iter().any(|o| o == target))
        });
        if !listening || !has_host {
            return Ok(());
        }
        timeout(
            Duration::from_secs(30),
            self.github.renew_lease(repo, now + LEASE_FOR_SECS),
        )
        .await
        .map_err(|_| CiError::Timeout)??;
        st.leased.insert(repo.to_owned(), now + LEASE_EVERY_SECS);
        Ok(())
    }

    async fn reap_all(
        &self,
        st: &mut PoolState,
        repos: &BTreeMap<String, CiRepo>,
        alive: &BTreeMap<String, BTreeSet<String>>,
        failures: &mut Vec<CiError>,
    ) {
        for repo in repos.keys() {
            let now = self.clock.now_secs();
            if st.reaped.get(repo).is_some_and(|&next| now < next) {
                continue;
            }
            let repo_alive = alive.get(repo);
            match self.reap(repo, repo_alive).await {
                Ok(()) => {
                    st.reaped.insert(repo.clone(), now + REAP_EVERY_SECS);
                }
                Err(err) => failures.push(err),
            }
        }
    }

    async fn reap(&self, repo: &str, alive: Option<&BTreeSet<String>>) -> Result<(), CiError> {
        let registered = self.github.list_runners(repo).await?;
        for runner in registered {
            let is_ours = runner.name.starts_with(NAME_PREFIX);
            let is_alive = alive.is_some_and(|set| set.contains(&runner.name));
            if !is_ours || runner.status != "offline" || runner.busy || is_alive {
                continue;
            }
            self.github.delete_runner(repo, runner.id).await?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct ProbeAcc {
    surveyed: BTreeMap<String, SurveyedHost>,
    failures: Vec<CiError>,
    failed_names: Vec<String>,
}

type ProbeOutcome =
    Result<Result<(Arc<dyn HostDriver>, Vec<Runner>, EgressState), CiError>, tokio::time::error::Elapsed>;

fn record_probe_outcome(
    st: &mut PoolState,
    host: HostInfo,
    outcome: ProbeOutcome,
    acc: &mut ProbeAcc,
) {
    match outcome {
        Ok(Ok((driver, runners, egress))) => {
            if runners.is_empty() && egress == EgressState::Absent {
                st.ci_clean.insert(host.name.clone());
            } else {
                st.ci_clean.remove(&host.name);
            }
            let name = host.name.clone();
            acc.surveyed.insert(
                name,
                SurveyedHost {
                    host,
                    driver,
                    runners,
                    egress,
                },
            );
        }
        Ok(Err(err)) => {
            acc.failures
                .push(CiError::Other(format!("host {}: {err}", host.name)));
            acc.failed_names.push(host.name);
        }
        Err(_) => {
            acc.failures.push(CiError::Other(format!(
                "host {}: deadline exceeded",
                host.name
            )));
            acc.failed_names.push(host.name);
        }
    }
}

fn collect_running(
    view: &Survey,
    key: &ScaleSetKey,
) -> (Vec<BoxRecord>, BTreeMap<String, usize>, usize, usize) {
    let mut boxes = view.boxes.clone();
    let mut held: BTreeMap<String, usize> = BTreeMap::new();
    let (mut running, mut others) = (0usize, 0usize);
    for host in view.hosts.values() {
        for r in &host.runners {
            if !r.running {
                continue;
            }
            boxes.push(runner_box(&r.name, &host.host.name, r.size));
            *held.entry(host.host.name.clone()).or_insert(0) += 1;
            if r.repo == key.repo {
                if r.size.name == key.size {
                    running += 1;
                } else {
                    others += 1;
                }
            }
        }
    }
    (boxes, held, running, others)
}

fn wanted_scale_sets(repos: &[CiRepo]) -> BTreeSet<ScaleSetKey> {
    let mut wanted = BTreeSet::new();
    for repo in repos {
        for size in SIZES {
            wanted.insert(ScaleSetKey {
                repo: repo.repo.clone(),
                size,
            });
        }
    }
    wanted
}

fn should_reclaim(
    repos: &BTreeMap<String, CiRepo>,
    rows: &[LifecycleBox],
    services: &[ServiceRecord],
) -> bool {
    repos.is_empty()
        || rows.iter().any(|r| {
            r.record.state == BoxState::Pending
                && r.record.image != RUNNER_IMAGE
                && r.record.reason == PendingReason::Disk
        })
        || services.iter().any(|s| {
            s.state == ServiceState::Pending && s.reason == ServicePendingReason::NoDisk
        })
}

fn first_error(failures: Vec<CiError>) -> Result<(), CiError> {
    if failures
        .iter()
        .any(|e| matches!(e, CiError::NoGitHubCredential))
    {
        return Err(CiError::NoGitHubCredential);
    }
    if failures.is_empty() {
        return Ok(());
    }
    let joined = failures
        .into_iter()
        .map(|e| e.to_string())
        .collect::<Vec<_>>()
        .join("; ");
    Err(CiError::Other(joined))
}
