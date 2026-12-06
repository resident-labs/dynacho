use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_workflows_core::{
    CancelFlag, DEFAULT_WORKFLOW_TIMEOUT_SECS, MAX_FAILED_STEPS_SUMMARY, PauseState, RunReplyInput,
    ScriptEnd, ScriptReply, ScriptRequest, ScriptRuntime, ServiceMode, ServiceRunState, StepState,
    StepUsage, WORKER_MEMORY_BYTES, WorkflowEffective, WorkflowFeature, WorkflowRunRecord,
    WorkflowState, WorkflowStepRecord, effective_worker_limit, format_run_reply, is_step_paused,
    settings_over,
};
use serde::Deserialize;
use tokio::sync::{Notify, Semaphore, broadcast, mpsc};

use crate::host::{Host, HostError};
use crate::integrations;
use crate::quickjs::QuickJsRuntime;
use crate::store;
use crate::workers::TurnSettledEvent;

mod bridge;
mod recovery;
mod service_queue;

use bridge::{RunBridge, RunBridgeMeta};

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
    queue_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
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
            queue_locks: Mutex::new(HashMap::new()),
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

    pub(crate) fn queue_lock(&self, sub_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.queue_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            locks
                .entry(sub_id.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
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
            let Ok(Some(run)) = store::get_run(host, run_id).await else {
                return true;
            };
            let state = PauseState {
                paused: run.paused,
                paused_steps: run.paused_steps,
                released_steps: run.released_steps,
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
        let _stop_vm = CancelOnDrop(vm_cancel.clone());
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
        if run_v.state != WorkflowState::Running {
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
                        &run_v.room_id,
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
        let mut stopped = false;
        let updated = store::update_run(host, run_id, |r| {
            if r.state != WorkflowState::Running {
                return Ok(());
            }
            stopped = true;
            r.state = WorkflowState::Stopped;
            r.ended_at_ms = Some(now);
            if !r.subscription_id.is_empty() {
                r.served.state = ServiceRunState::Ended;
            }
            Ok(())
        })
        .await?;
        if !stopped {
            return Ok(());
        }
        integrations::release_workflow(host, &updated.starter, &updated.id).await;
        if close_run_session {
            let _ = integrations::close_session(host, &updated.room_id, &updated.session_id).await;
        }
        Ok(())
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
            integrations::progress_workflow(host, &run_v.starter, &run_v.id).await;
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

struct CancelOnDrop(CancelFlag);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn lease_delay(now_ms: i64, until_ms: i64) -> Duration {
    Duration::from_millis(until_ms.saturating_sub(now_ms).max(0).unsigned_abs() + HANDLER_POLL_MS)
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
