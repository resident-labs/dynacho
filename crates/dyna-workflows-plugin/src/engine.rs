use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use dyna_workflows_core::{
    BoxFuture, CancelFlag, ClaimRequest, DEFAULT_WORKFLOW_TIMEOUT_SECS, HandlerEvent, HostBridge,
    LEASE_RENEW_MS, MAX_FAILED_STEPS_SUMMARY, MAX_STATUS_LINES, PauseState, RunReplyInput,
    RuntimeError, ScriptCall, ScriptEnd, ScriptReply, ScriptRequest, ScriptRuntime, ServiceMode,
    ServiceRunState, StatusLine, StepKeyInput, StepKeyTracker, StepKind, StepState, StepUsage,
    WORKER_MEMORY_BYTES, WorkflowEffective, WorkflowFeature, WorkflowRunRecord, WorkflowState,
    WorkflowStepRecord, ack_service_event, claim_service_events, effective_worker_limit,
    format_run_reply, is_step_paused, normalize_status_line, renew_service_lease, settings_over,
};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{Notify, Semaphore, broadcast, mpsc};

use crate::host::{Host, HostError};
use crate::integrations;
use crate::quickjs::QuickJsRuntime;
use crate::store;
use crate::workers::{self, StepExecCtx, TurnSettledEvent, fail_reply, ok_reply};

const UNSUPPORTED_OP_REASON: &str = "not supported yet: needs a workspace-bound exec primitive";
const HANDLER_POLL_MS: u64 = 25;
const DEFAULT_BOX_MEMORY_BYTES: u64 = 4 * WORKER_MEMORY_BYTES;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SessionStepEvent {
    pub session_id: String,
    #[serde(default)]
    pub tool_calls: u32,
    #[serde(default)]
    pub usage: StepUsage,
    #[serde(default)]
    pub at_ms: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SessionClosedEvent {
    #[allow(dead_code)]
    pub room_id: String,
    #[serde(default)]
    pub closed: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RespHoldBrief {
    pub kind: String,
    pub id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RespTransferredEvent {
    pub to_session_id: String,
    #[serde(default)]
    pub holds: Vec<RespHoldBrief>,
}

struct ActiveRunHandle {
    vm_cancel: CancelFlag,
    run_cancel: CancelFlag,
    worker_sem: Arc<Semaphore>,
    boot_id: String,
}

pub(crate) struct WorkflowEngine {
    runtime: Arc<dyn ScriptRuntime>,
    active_runs: Mutex<HashMap<String, ActiveRunHandle>>,
    running_steps: Mutex<HashMap<(String, String), broadcast::Sender<ScriptReply>>>,
    worker_waiters: Mutex<HashMap<String, mpsc::UnboundedSender<TurnSettledEvent>>>,
    settled_buffer: Mutex<HashMap<String, Vec<TurnSettledEvent>>>,
    pause_notify: Arc<Notify>,
    owner: String,
    handler_deadline: Duration,
}

impl WorkflowEngine {
    pub(crate) fn new() -> Self {
        Self::with_runtime(Arc::new(QuickJsRuntime::new()))
    }

    pub(crate) fn with_runtime(runtime: Arc<dyn ScriptRuntime>) -> Self {
        Self {
            runtime,
            active_runs: Mutex::new(HashMap::new()),
            running_steps: Mutex::new(HashMap::new()),
            worker_waiters: Mutex::new(HashMap::new()),
            settled_buffer: Mutex::new(HashMap::new()),
            pause_notify: Arc::new(Notify::new()),
            owner: store::generate_id("host").unwrap_or_else(|_| "host_0".to_owned()),
            handler_deadline: Duration::from_secs(u64::from(DEFAULT_WORKFLOW_TIMEOUT_SECS)),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_handler_deadline(mut self, deadline: Duration) -> Self {
        self.handler_deadline = deadline;
        self
    }

    pub(crate) fn owner(&self) -> &str {
        &self.owner
    }

    pub(crate) fn notify_pause_changed(&self) {
        self.pause_notify.notify_waiters();
    }

    pub(crate) fn worker_semaphore(&self, run_id: &str) -> Option<Arc<Semaphore>> {
        self.active_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(run_id)
            .map(|h| Arc::clone(&h.worker_sem))
    }

    pub(crate) fn boot_id(&self, run_id: &str) -> Option<String> {
        self.active_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(run_id)
            .map(|h| h.boot_id.clone())
    }

    pub(crate) fn cancel_all(&self) {
        let mut guard = self.active_runs.lock().unwrap_or_else(|e| e.into_inner());
        for (_, handle) in guard.drain() {
            handle.vm_cancel.cancel();
            handle.run_cancel.cancel();
        }
        self.pause_notify.notify_waiters();
    }

    pub(crate) fn cancel_run_all(&self, run_id: &str) {
        if let Some(handle) = self
            .active_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(run_id)
        {
            handle.vm_cancel.cancel();
            handle.run_cancel.cancel();
        }
        self.pause_notify.notify_waiters();
    }

    pub(crate) fn register_worker_waiter(
        &self,
        worker_session_id: &str,
    ) -> mpsc::UnboundedReceiver<TurnSettledEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        let buffered = self
            .settled_buffer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(worker_session_id);
        if let Some(events) = buffered {
            for ev in events {
                let _ = tx.send(ev);
            }
        }
        self.worker_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(worker_session_id.to_owned(), tx);
        rx
    }

    pub(crate) fn unregister_worker_waiter(&self, worker_session_id: &str) {
        self.worker_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(worker_session_id);
        self.settled_buffer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(worker_session_id);
    }

    pub(crate) async fn feature_allowed<H: Host + ?Sized>(
        &self,
        host: &H,
        room_id: &str,
        feature: WorkflowFeature,
    ) -> bool {
        let global = store::get_global_settings(host).await.unwrap_or_default();
        let room = store::get_room_settings(host, room_id).await.unwrap_or_default();
        let base = settings_over(&global, &WorkflowEffective::default());
        settings_over(&room, &base).allows(feature)
    }

    pub(crate) async fn effective_max_workers<H: Host + ?Sized>(
        &self,
        host: &H,
        room_id: &str,
    ) -> usize {
        let global = store::get_global_settings(host).await.unwrap_or_default();
        let room = store::get_room_settings(host, room_id).await.unwrap_or_default();
        let base = settings_over(&global, &WorkflowEffective::default());
        let effective = settings_over(&room, &base);
        (effective_worker_limit(DEFAULT_BOX_MEMORY_BYTES, &effective) as usize).max(1)
    }

    pub(crate) async fn wait_while_paused<H: Host + ?Sized>(
        &self,
        host: &H,
        run_id: &str,
        step_key: &str,
        cancel: &CancelFlag,
    ) -> bool {
        loop {
            if cancel.is_cancelled() {
                return true;
            }
            let Ok(Some(run_v)) = store::get_run(host, run_id).await else {
                return true;
            };
            let state = PauseState {
                paused: run_v.value.paused,
                paused_steps: run_v.value.paused_steps,
                released_steps: run_v.value.released_steps,
            };
            if !is_step_paused(&state, step_key) {
                return false;
            }
            tokio::select! {
                _ = self.pause_notify.notified() => {}
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
        }
    }

    fn ensure_active_handle(
        &self,
        run_id: &str,
        max_workers: usize,
        boot_id: &str,
    ) -> (CancelFlag, CancelFlag) {
        let vm_cancel = CancelFlag::new();
        let run_cancel = CancelFlag::new();
        let handle = ActiveRunHandle {
            vm_cancel: vm_cancel.clone(),
            run_cancel: run_cancel.clone(),
            worker_sem: Arc::new(Semaphore::new(max_workers.max(1))),
            boot_id: boot_id.to_owned(),
        };
        if let Some(prev) = self
            .active_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(run_id.to_owned(), handle)
        {
            prev.vm_cancel.cancel();
            prev.run_cancel.cancel();
        }
        (vm_cancel, run_cancel)
    }

    pub(crate) fn start_run_task(
        self: &Arc<Self>,
        host: Arc<dyn Host>,
        run: WorkflowRunRecord,
        max_workers: usize,
        boot_id: String,
    ) {
        let (vm_cancel, run_cancel) = self.ensure_active_handle(&run.id, max_workers, &boot_id);
        self.keep_run_lease(Arc::clone(&host), run.id.clone(), run_cancel.clone());
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            engine
                .drive_run(host, run, boot_id, (vm_cancel, run_cancel))
                .await;
        });
    }

    pub(crate) fn reload_run_task(
        self: &Arc<Self>,
        host: Arc<dyn Host>,
        run: WorkflowRunRecord,
        max_workers: usize,
    ) {
        let vm_cancel = CancelFlag::new();
        let (boot_id, run_cancel, created) = {
            let mut guard = self.active_runs.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.get_mut(&run.id) {
                existing.vm_cancel.cancel();
                existing.vm_cancel = vm_cancel.clone();
                (existing.boot_id.clone(), existing.run_cancel.clone(), false)
            } else {
                let id = store::generate_id("boot").unwrap_or_else(|_| "boot_0".to_owned());
                let run_cancel = CancelFlag::new();
                guard.insert(
                    run.id.clone(),
                    ActiveRunHandle {
                        vm_cancel: vm_cancel.clone(),
                        run_cancel: run_cancel.clone(),
                                    worker_sem: Arc::new(Semaphore::new(max_workers.max(1))),
                        boot_id: id.clone(),
                    },
                );
                (id, run_cancel, true)
            }
        };
        if created {
            self.keep_run_lease(Arc::clone(&host), run.id.clone(), run_cancel.clone());
        }
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            engine
                .drive_run(host, run, boot_id, (vm_cancel, run_cancel))
                .await;
        });
    }

    async fn drive_run(
        self: Arc<Self>,
        host: Arc<dyn Host>,
        run: WorkflowRunRecord,
        boot_id: String,
        cancels: (CancelFlag, CancelFlag),
    ) {
        let (vm_cancel, run_cancel) = cancels;
        let service_mode = (!run.subscription_id.is_empty()).then(|| ServiceMode {
            scope: format!("boot:{boot_id}"),
            row: 0,
            handler: None,
        });
        let bridge = Arc::new(RunBridge::new(
            Arc::clone(&self),
            Arc::clone(&host),
            RunBridgeMeta {
                run_id: run.id.clone(),
                profiles: run.profiles.clone(),
                service_key: String::new(),
            },
            (vm_cancel.clone(), run_cancel),
        ));
        let req = ScriptRequest {
            script: run.script.clone(),
            args: run.args.clone(),
            parent: String::new(),
            depth: 0,
            service_mode,
        };
        let outcome = self.runtime.execute(req, bridge, vm_cancel.clone()).await;
        if vm_cancel.is_cancelled() {
            return;
        }
        match outcome {
            Ok(end) if end.served && !run.subscription_id.is_empty() => {
                let _ = store::update_run(&*host, &run.id, |r| {
                    r.served.state = ServiceRunState::Serving;
                    Ok(())
                })
                .await;
                self.pump_service_queue(host, &run.subscription_id).await;
            }
            Ok(end) => self.finalize_run(&*host, &run.id, Ok(end)).await,
            Err(err) => self.finalize_run(&*host, &run.id, Err(err.to_string())).await,
        }
    }

    async fn finalize_run(
        &self,
        host: &dyn Host,
        run_id: &str,
        outcome: Result<ScriptEnd, String>,
    ) {
        let now = host.now_ms();
        let (next_state, result_text, err_text) = match outcome {
            Ok(end) => match end.failure {
                Some(fail) => (WorkflowState::Failed, String::new(), fail.report),
                None => (WorkflowState::Done, end.value, String::new()),
            },
            Err(err) => (WorkflowState::Failed, String::new(), err),
        };
        let Ok(updated) = store::update_run(host, run_id, |r| {
            if r.state != WorkflowState::Running {
                return Ok(());
            }
            r.state = next_state;
            r.result = result_text.clone();
            r.error = err_text.clone();
            r.ended_at_ms = Some(now);
            if !r.subscription_id.is_empty() {
                r.served.state = ServiceRunState::Ended;
            }
            Ok(())
        })
        .await
        else {
            return;
        };
        self.active_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(run_id);
        let steps = store::list_run_steps(host, run_id).await.unwrap_or_default();
        send_run_reply(host, &updated, &steps).await;
        integrations::release_workflow(host, &updated.starter, &updated.id).await;
        let _ = integrations::close_session(host, &updated.room_id, &updated.session_id).await;
    }

    pub(crate) async fn stop_run(
        &self,
        host: &dyn Host,
        run_id: &str,
        close_run_session: bool,
    ) -> Result<(), HostError> {
        self.cancel_run_all(run_id);
        self.active_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(run_id);
        let now = host.now_ms();
        let Some(run_v) = store::get_run(host, run_id).await? else {
            return Ok(());
        };
        if run_v.value.state != WorkflowState::Running {
            return Ok(());
        }
        let steps = store::list_run_steps(host, run_id).await.unwrap_or_default();
        for mut step in steps {
            if step.state == StepState::Running {
                if !step.worker_session_id.is_empty() {
                    self.unregister_worker_waiter(&step.worker_session_id);
                    let _ = store::delete_worker_binding(host, &step.worker_session_id).await;
                    let _ = integrations::close_session(
                        host,
                        &run_v.value.room_id,
                        &step.worker_session_id,
                    )
                    .await;
                }
                step.state = StepState::Failed;
                step.reason = "the run ended first".to_owned();
                step.ended_at_ms = Some(now);
                let _ = store::put_step(host, run_id, &step).await;
            }
        }
        let updated = store::update_run(host, run_id, |r| {
            r.state = WorkflowState::Stopped;
            r.ended_at_ms = Some(now);
            if !r.subscription_id.is_empty() {
                r.served.state = ServiceRunState::Ended;
            }
            Ok(())
        })
        .await?;
        integrations::release_workflow(host, &updated.starter, &updated.id).await;
        if close_run_session {
            let _ = integrations::close_session(host, &updated.room_id, &updated.session_id).await;
        }
        Ok(())
    }

    pub(crate) async fn mount_recovery(self: &Arc<Self>, host: Arc<dyn Host>) {
        let Ok(rooms) = store::list_indexed_rooms(&*host).await else {
            return;
        };
        for room_id in rooms {
            let Ok(run_ids) = store::list_room_run_ids(&*host, &room_id).await else {
                continue;
            };
            for run_id in run_ids {
                self.recover_run(Arc::clone(&host), run_id).await;
            }
        }
    }

    async fn recover_run(self: &Arc<Self>, host: Arc<dyn Host>, run_id: String) {
        let run = match self.claim_run(&*host, &run_id).await {
            RunClaim::Taken(run) => run,
            RunClaim::Held { until_ms } => {
                self.retry_recovery_at(host, run_id, until_ms);
                return;
            }
            RunClaim::Skipped => return,
        };
        let tree_info = integrations::load_room_tree(&*host, &run.room_id).await.ok();
        let max_workers = self.effective_max_workers(&*host, &run.room_id).await;
        let boot_id = store::generate_id("boot").unwrap_or_else(|_| "boot_recover".to_owned());
        let (vm_cancel, run_cancel) = self.ensure_active_handle(&run.id, max_workers, &boot_id);
        self.keep_run_lease(Arc::clone(&host), run.id.clone(), run_cancel.clone());
        self.reconcile_running_steps(Arc::clone(&host), &run, tree_info.as_ref(), run_cancel.clone())
            .await;
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            engine
                .drive_run(host, run, boot_id, (vm_cancel, run_cancel))
                .await;
        });
    }

    async fn claim_run(&self, host: &dyn Host, run_id: &str) -> RunClaim {
        if self.boot_id(run_id).is_some() {
            return RunClaim::Skipped;
        }
        let now = host.now_ms();
        let mut taken = false;
        let claimed = store::update_run(host, run_id, |r| {
            taken = false;
            if r.state == WorkflowState::Running && !r.lease.is_live(now) {
                r.lease.take(&self.owner, now);
                taken = true;
            }
            Ok(())
        })
        .await;
        match claimed {
            Ok(run) if taken => RunClaim::Taken(run),
            Ok(run) if run.state == WorkflowState::Running && run.lease.claimed_by != self.owner => {
                RunClaim::Held {
                    until_ms: run.lease.lease_until_ms,
                }
            }
            _ => RunClaim::Skipped,
        }
    }

    fn retry_recovery_at(self: &Arc<Self>, host: Arc<dyn Host>, run_id: String, until_ms: i64) {
        let delay = lease_delay(host.now_ms(), until_ms);
        let engine = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if let Some(engine) = Weak::upgrade(&engine) {
                engine.recover_run(host, run_id).await;
            }
        });
    }

    fn keep_run_lease(self: &Arc<Self>, host: Arc<dyn Host>, run_id: String, run_cancel: CancelFlag) {
        let engine = Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(LEASE_RENEW_MS.unsigned_abs())).await;
                let Some(engine) = Weak::upgrade(&engine) else {
                    return;
                };
                if run_cancel.is_cancelled() {
                    return;
                }
                match engine.renew_run_lease(&*host, &run_id).await {
                    Renewal::Held => {}
                    Renewal::Ended => return,
                    Renewal::Lost => {
                        engine.abandon_run(&run_id);
                        return;
                    }
                }
            }
        });
    }

    async fn renew_run_lease(&self, host: &dyn Host, run_id: &str) -> Renewal {
        let now = host.now_ms();
        let mut renewal = Renewal::Ended;
        let res = store::update_run(host, run_id, |r| {
            renewal = if r.state != WorkflowState::Running {
                Renewal::Ended
            } else if r.lease.renew(&self.owner, now) {
                Renewal::Held
            } else {
                Renewal::Lost
            };
            Ok(())
        })
        .await;
        match res {
            Ok(_) => renewal,
            Err(_) => Renewal::Held,
        }
    }

    fn abandon_run(&self, run_id: &str) {
        self.cancel_run_all(run_id);
        self.active_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(run_id);
    }

    async fn reconcile_running_steps(
        self: &Arc<Self>,
        host: Arc<dyn Host>,
        run: &WorkflowRunRecord,
        tree_info: Option<&integrations::RoomTreeInfo>,
        run_cancel: CancelFlag,
    ) {
        let Ok(steps) = store::list_run_steps(&*host, &run.id).await else {
            return;
        };
        for step in steps {
            if step.state != StepState::Running {
                continue;
            }
            let busy_agent = step.kind == StepKind::Agent
                && !step.worker_session_id.is_empty()
                && tree_info.is_some_and(|info| {
                    info.sessions
                        .get(&step.worker_session_id)
                        .is_some_and(|s| s.session.state != "closed" && s.busy)
                });
            if busy_agent {
                self.spawn_reattached_step(Arc::clone(&host), run.clone(), step, run_cancel.clone());
                continue;
            }
            if !step.worker_session_id.is_empty() {
                let _ = integrations::close_session(&*host, &run.room_id, &step.worker_session_id)
                    .await;
                let _ = store::delete_worker_binding(&*host, &step.worker_session_id).await;
            }
            let _ = store::delete_step(&*host, &run.id, &step.key).await;
        }
    }

    fn spawn_reattached_step(
        self: &Arc<Self>,
        host: Arc<dyn Host>,
        run: WorkflowRunRecord,
        step: WorkflowStepRecord,
        run_cancel: CancelFlag,
    ) {
        let Ok(_) = self.register_step_channel(&run.id, &step.key) else {
            return;
        };
        let engine = Arc::clone(self);
        let run_id = run.id.clone();
        let key = step.key.clone();
        tokio::spawn(async move {
            let ctx = StepExecCtx {
                engine: Arc::clone(&engine),
                host,
                run_id: run_id.clone(),
                step_key: key.clone(),
                profile: step.profile.clone(),
                cancel: run_cancel,
                service_key: String::new(),
            };
            let reply = workers::reattach_agent_step(ctx, run, step).await;
            engine.finish_running_step(&run_id, &key, &reply);
        });
    }

    pub(crate) async fn pump_service_queue(self: &Arc<Self>, host: Arc<dyn Host>, sub_id: &str) {
        let Ok(Some(run_id)) = store::get_run_by_sub(&*host, sub_id).await else {
            return;
        };
        let Ok(Some(run_v)) = store::get_run(&*host, &run_id).await else {
            return;
        };
        let Some(boot_id) = self.boot_id(&run_id) else {
            return;
        };
        if run_v.value.state != WorkflowState::Running {
            return;
        }
        let now = host.now_ms();
        let req = ClaimRequest {
            owner: &self.owner,
            now_ms: now,
            limit: 16,
        };
        let Ok(outcome) = store::update_service_queue(&*host, sub_id, |q| {
            claim_service_events(&mut q.rows, &req)
        })
        .await
        else {
            return;
        };
        if let Some(retry_at) = outcome.retry_at_ms {
            self.retry_pump_at(Arc::clone(&host), sub_id.to_owned(), retry_at);
        }
        self.report_poisoned_rows(&*host, &run_v.value, outcome.poisoned)
            .await;
        for row in outcome.claimed {
            let engine = Arc::clone(self);
            let (host, run) = (Arc::clone(&host), run_v.value.clone());
            let dispatch = ServiceDispatch {
                sub_id: sub_id.to_owned(),
                boot_id: boot_id.clone(),
                row,
            };
            tokio::spawn(async move {
                engine.run_service_handler(host, run, dispatch).await;
            });
        }
    }

    fn retry_pump_at(self: &Arc<Self>, host: Arc<dyn Host>, sub_id: String, at_ms: i64) {
        let delay = lease_delay(host.now_ms(), at_ms);
        let engine = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if let Some(engine) = Weak::upgrade(&engine) {
                engine.pump_service_queue(host, &sub_id).await;
            }
        });
    }

    async fn report_poisoned_rows(
        &self,
        host: &dyn Host,
        run: &WorkflowRunRecord,
        poisoned: Vec<dyna_workflows_core::ServiceEventRow>,
    ) {
        for row in poisoned {
            let msg = format!(
                "workflow service '{}' dropped event row {} (key '{}') after {} hand-overs",
                run.name, row.row_id, row.key, row.attempts
            );
            let target = (!run.starter.is_empty()).then_some(run.starter.as_str());
            integrations::post_notice(host, &run.room_id, target, &msg).await;
            let _ = store::update_run(host, &run.id, |r| {
                r.served.failed = r.served.failed.saturating_add(1);
                Ok(())
            })
            .await;
        }
    }

    async fn run_service_handler(
        self: Arc<Self>,
        host: Arc<dyn Host>,
        run: WorkflowRunRecord,
        dispatch: ServiceDispatch,
    ) {
        let ServiceDispatch { sub_id, boot_id, row } = dispatch;
        let run_cancel = self
            .active_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&run.id)
            .map(|h| h.run_cancel.clone())
            .unwrap_or_default();
        let vm_cancel = CancelFlag::new();
        let req = build_service_request(&run, &boot_id, &row);
        let bridge = Arc::new(RunBridge::new(
            Arc::clone(&self),
            Arc::clone(&host),
            RunBridgeMeta {
                run_id: run.id.clone(),
                profiles: run.profiles.clone(),
                service_key: row.key.clone(),
            },
            (vm_cancel.clone(), run_cancel.clone()),
        ));
        let exec = self.runtime.execute(req, bridge, vm_cancel.clone());
        tokio::pin!(exec);
        let (res, end) = tokio::select! {
            res = &mut exec => (res, RowEnd::Finished),
            end = self.guard_row(&*host, (&sub_id, row.row_id), &run_cancel) => {
                vm_cancel.cancel();
                ((&mut exec).await, end)
            }
        };
        let failed = match (end, res) {
            (RowEnd::Finished, Ok(end)) => end.failure.is_some(),
            (RowEnd::Finished, Err(RuntimeError::Cancelled)) => return,
            (RowEnd::Finished | RowEnd::Deadline, _) => true,
            (RowEnd::RunCancelled | RowEnd::LeaseLost, _) => return,
        };
        self.finish_service_row(host, (&run.id, &sub_id), row.row_id, failed)
            .await;
    }

    async fn guard_row(
        &self,
        host: &dyn Host,
        row: (&str, i64),
        run_cancel: &CancelFlag,
    ) -> RowEnd {
        let (sub_id, row_id) = row;
        let started = tokio::time::Instant::now();
        let mut renewed = started;
        loop {
            tokio::time::sleep(Duration::from_millis(HANDLER_POLL_MS)).await;
            if run_cancel.is_cancelled() {
                return RowEnd::RunCancelled;
            }
            if started.elapsed() >= self.handler_deadline {
                return RowEnd::Deadline;
            }
            if renewed.elapsed() >= Duration::from_millis(LEASE_RENEW_MS.unsigned_abs()) {
                renewed = tokio::time::Instant::now();
                let now = host.now_ms();
                let held = store::update_service_queue(host, sub_id, |q| {
                    renew_service_lease(&mut q.rows, row_id, &self.owner, now)
                })
                .await;
                if held == Ok(false) {
                    return RowEnd::LeaseLost;
                }
            }
        }
    }

    async fn finish_service_row(
        self: Arc<Self>,
        host: Arc<dyn Host>,
        ids: (&str, &str),
        row_id: i64,
        failed: bool,
    ) {
        let (run_id, sub_id) = ids;
        let _ = store::update_service_queue(&*host, sub_id, |q| {
            ack_service_event(&mut q.rows, row_id)
        })
        .await;
        let now = host.now_ms();
        let _ = store::update_run(&*host, run_id, |r| {
            if failed {
                r.served.failed = r.served.failed.saturating_add(1);
            } else {
                r.served.handled = r.served.handled.saturating_add(1);
            }
            r.served.last_event_ms = Some(now);
            Ok(())
        })
        .await;
        self.pump_service_queue(host, sub_id).await;
    }

    pub(crate) async fn on_session_step(&self, host: &dyn Host, ev: SessionStepEvent) {
        let Ok(Some(binding)) = store::get_worker_binding(host, &ev.session_id).await else {
            return;
        };
        let now = if ev.at_ms > 0 { ev.at_ms } else { host.now_ms() };
        let _ = store::update_step(host, &binding.run_id, &binding.step_key, |step| {
            step.tool_calls = step.tool_calls.saturating_add(ev.tool_calls);
            step.usage = step.usage.plus(&ev.usage);
            step.last_activity_ms = Some(now);
        })
        .await;
        if let Ok(Some(run_v)) = store::get_run(host, &binding.run_id).await {
            integrations::progress_workflow(host, &run_v.value.starter, &run_v.value.id).await;
        }
    }

    pub(crate) async fn on_session_turn_settled(&self, host: &dyn Host, ev: TurnSettledEvent) {
        let tx = self
            .worker_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&ev.session_id)
            .cloned();
        if let Some(sender) = tx {
            let _ = sender.send(ev);
            return;
        }
        if store::get_worker_binding(host, &ev.session_id)
            .await
            .ok()
            .flatten()
            .is_some()
        {
            self.settled_buffer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(ev.session_id.clone())
                .or_default()
                .push(ev);
        }
    }

    pub(crate) async fn on_session_closed(&self, host: &dyn Host, ev: SessionClosedEvent) {
        for session_id in ev.closed {
            self.unregister_worker_waiter(&session_id);
            if let Ok(Some(run_id)) = store::get_run_by_session(host, &session_id).await {
                let _ = self.stop_run(host, &run_id, false).await;
            }
        }
    }

    pub(crate) async fn on_responsibilities_transferred(
        &self,
        host: &dyn Host,
        ev: RespTransferredEvent,
    ) {
        for hold in ev.holds {
            if hold.kind != "workflow" {
                continue;
            }
            let _ = store::update_run(host, &hold.id, |r| {
                r.starter = ev.to_session_id.clone();
                Ok(())
            })
            .await;
        }
    }

    fn register_step_channel(
        &self,
        run_id: &str,
        step_key: &str,
    ) -> Result<broadcast::Receiver<ScriptReply>, broadcast::Receiver<ScriptReply>> {
        let mut guard = self.running_steps.lock().unwrap_or_else(|e| e.into_inner());
        let key = (run_id.to_owned(), step_key.to_owned());
        if let Some(tx) = guard.get(&key) {
            return Err(tx.subscribe());
        }
        let (tx, rx) = broadcast::channel(4);
        guard.insert(key, tx);
        Ok(rx)
    }

    fn finish_running_step(&self, run_id: &str, step_key: &str, reply: &ScriptReply) {
        let key = (run_id.to_owned(), step_key.to_owned());
        if let Some(tx) = self
            .running_steps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key)
        {
            let _ = tx.send(reply.clone());
        }
    }
}

impl Drop for WorkflowEngine {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

enum RunClaim {
    Taken(WorkflowRunRecord),
    Held { until_ms: i64 },
    Skipped,
}

enum Renewal {
    Held,
    Lost,
    Ended,
}

enum RowEnd {
    Finished,
    RunCancelled,
    LeaseLost,
    Deadline,
}

fn lease_delay(now_ms: i64, until_ms: i64) -> Duration {
    Duration::from_millis(until_ms.saturating_sub(now_ms).max(0).unsigned_abs() + HANDLER_POLL_MS)
}

struct ServiceDispatch {
    sub_id: String,
    boot_id: String,
    row: dyna_workflows_core::ServiceEventRow,
}

struct RunBridgeMeta {
    run_id: String,
    profiles: Vec<String>,
    service_key: String,
}

struct RunBridge {
    engine: Arc<WorkflowEngine>,
    host: Arc<dyn Host>,
    handle: tokio::runtime::Handle,
    run_id: String,
    profiles: Vec<String>,
    service_key: String,
    vm_cancel: CancelFlag,
    run_cancel: CancelFlag,
    tracker: Mutex<StepKeyTracker>,
}

impl RunBridge {
    fn new(
        engine: Arc<WorkflowEngine>,
        host: Arc<dyn Host>,
        meta: RunBridgeMeta,
        cancels: (CancelFlag, CancelFlag),
    ) -> Self {
        Self {
            engine,
            host,
            handle: tokio::runtime::Handle::current(),
            run_id: meta.run_id,
            profiles: meta.profiles,
            service_key: meta.service_key,
            vm_cancel: cancels.0,
            run_cancel: cancels.1,
            tracker: Mutex::new(StepKeyTracker::new()),
        }
    }

    fn next_step_key(&self, call: &ScriptCall, effective_profile: &str) -> String {
        let mut tracker = self.tracker.lock().unwrap_or_else(|e| e.into_inner());
        tracker.next_key(&StepKeyInput {
            op: &call.op,
            payload: &call.payload,
            opts: Some(&call.opts),
            parent: &call.parent,
            effective_profile,
            scope: &call.scope,
        })
    }

    fn resolve_profile(&self, call: &ScriptCall) -> String {
        call.opts
            .get("profile")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| self.profiles.first().cloned())
            .unwrap_or_default()
    }

    fn step_ctx(&self, step_key: String, profile: String) -> StepExecCtx {
        StepExecCtx {
            engine: Arc::clone(&self.engine),
            host: Arc::clone(&self.host),
            run_id: self.run_id.clone(),
            step_key,
            profile,
            cancel: self.run_cancel.clone(),
            service_key: self.service_key.clone(),
        }
    }
}

impl HostBridge for RunBridge {
    fn call(&self, call: ScriptCall) -> BoxFuture<'_, ScriptReply> {
        Box::pin(async move {
            let profile = self.resolve_profile(&call);
            if matches!(call.op.as_str(), "state_get" | "state_set") {
                let ctx = self.step_ctx(String::new(), profile);
                return workers::execute_state_step(&ctx, &call).await;
            }
            let key = self.next_step_key(&call, &profile);
            if let Ok(Some(existing)) = store::get_step(&*self.host, &self.run_id, &key).await
                && existing.value.state == StepState::Done
            {
                return replay_done_step(&existing.value);
            }
            let mut rx = match self.engine.register_step_channel(&self.run_id, &key) {
                Err(existing_rx) => existing_rx,
                Ok(new_rx) => {
                    let ctx = self.step_ctx(key.clone(), profile);
                    let engine = Arc::clone(&self.engine);
                    let run_id = self.run_id.clone();
                    let key_c = key.clone();
                    self.handle.spawn(async move {
                        let reply = dispatch_step_op(&ctx, &call).await;
                        engine.finish_running_step(&run_id, &key_c, &reply);
                    });
                    new_rx
                }
            };
            wait_step_reply(&mut rx, &self.vm_cancel, &key).await
        })
    }

    fn send(&self, call: ScriptCall) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if call.op == "status" {
                let raw = call.payload.as_str().unwrap_or_default();
                let line = normalize_status_line(raw);
                if line.is_empty() {
                    return;
                }
                let at_ms = self.host.now_ms();
                let _ = store::update_run(&*self.host, &self.run_id, |r| {
                    r.status_lines.push(StatusLine {
                        text: line.clone(),
                        at_ms,
                    });
                    if r.status_lines.len() > MAX_STATUS_LINES {
                        let excess = r.status_lines.len() - MAX_STATUS_LINES;
                        r.status_lines.drain(0..excess);
                    }
                    Ok(())
                })
                .await;
            }
        })
    }
}

async fn dispatch_step_op(ctx: &StepExecCtx, call: &ScriptCall) -> ScriptReply {
    match call.op.as_str() {
        "agent" => workers::execute_agent_step(ctx, call).await,
        "post" => workers::execute_post_step(ctx, call).await,
        "run" | "merge" | "workflow" => fail_reply(&ctx.step_key, UNSUPPORTED_OP_REASON, ""),
        other => fail_reply(&ctx.step_key, &format!("unsupported workflow op '{other}'"), ""),
    }
}

async fn wait_step_reply(
    rx: &mut broadcast::Receiver<ScriptReply>,
    vm_cancel: &CancelFlag,
    step_key: &str,
) -> ScriptReply {
    loop {
        if vm_cancel.is_cancelled() {
            return fail_reply(step_key, "workflow vm cancelled", "");
        }
        tokio::select! {
            res = rx.recv() => {
                return res.unwrap_or_else(|_| fail_reply(step_key, "joined step channel closed", ""));
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
        }
    }
}

async fn send_run_reply(host: &dyn Host, run: &WorkflowRunRecord, steps: &[WorkflowStepRecord]) {
    let failed_all: Vec<String> = steps
        .iter()
        .filter(|s| s.state == StepState::Failed)
        .map(|s| {
            if s.reason.is_empty() {
                s.name.clone()
            } else {
                format!("{}: {}", s.name, s.reason)
            }
        })
        .collect();
    let failed_count = failed_all.len();
    let failed_steps: Vec<String> = failed_all
        .into_iter()
        .take(MAX_FAILED_STEPS_SUMMARY)
        .collect();
    let data_json = (!run.result.is_empty()).then_some(run.result.as_str());
    let reply = format_run_reply(&RunReplyInput {
        run_name: &run.name,
        state: run.state,
        is_subscription: !run.subscription_id.is_empty(),
        final_text: "",
        data_json,
        error: &run.error,
        failed_count,
        failed_steps: &failed_steps,
    });
    if reply.suppressed {
        return;
    }
    let body = if !reply.text.is_empty() {
        reply.text
    } else {
        reply.error
    };
    if !body.is_empty() {
        let target = (!run.starter.is_empty()).then_some(run.starter.as_str());
        integrations::post_notice(host, &run.room_id, target, &body).await;
    }
}

fn build_service_request(
    run: &WorkflowRunRecord,
    boot_id: &str,
    row: &dyna_workflows_core::ServiceEventRow,
) -> ScriptRequest {
    ScriptRequest {
        script: run.script.clone(),
        args: run.args.clone(),
        parent: String::new(),
        depth: 0,
        service_mode: Some(ServiceMode {
            scope: format!("boot:{boot_id}"),
            row: row.row_id,
            handler: Some(HandlerEvent {
                row: row.row_id,
                key: row.key.clone(),
                event: row.event.clone(),
            }),
        }),
    }
}

fn replay_done_step(step: &WorkflowStepRecord) -> ScriptReply {
    let val = serde_json::from_str::<Value>(&step.result)
        .unwrap_or_else(|_| Value::String(step.result.clone()));
    ok_reply(val)
}
