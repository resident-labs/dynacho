use std::sync::{Arc, Mutex};

use dyna_workflows_core::{
    BoxFuture, CancelFlag, HostBridge, MAX_STATUS_LINES, ScriptCall, ScriptReply, StatusLine,
    StepKeyInput, StepKeyTracker, StepState, WorkflowStepRecord, normalize_status_line,
};
use serde_json::Value;
use tokio::sync::broadcast;

use super::WorkflowEngine;
use crate::host::Host;
use crate::store;
use crate::workers::{self, StepExecCtx, fail_reply, ok_reply};

const UNSUPPORTED_OP_REASON: &str = "not supported yet: needs a workspace-bound exec primitive";

pub(super) struct RunBridgeMeta {
    pub(super) run_id: String,
    pub(super) profiles: Vec<String>,
    pub(super) service_key: String,
}

pub(super) struct RunBridge {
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
    pub(super) fn new(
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
            if let Ok(Some(existing)) = store::get_step(&*self.host, &self.run_id, &key).await {
                match existing.state {
                    StepState::Done => return replay_done_step(&existing),
                    StepState::Stopped => return fail_reply(&key, &existing.reason, ""),
                    StepState::Running | StepState::Failed => {}
                }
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
        other => fail_reply(
            &ctx.step_key,
            &format!("unsupported workflow op '{other}'"),
            "",
        ),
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

fn replay_done_step(step: &WorkflowStepRecord) -> ScriptReply {
    let val = serde_json::from_str::<Value>(&step.result)
        .unwrap_or_else(|_| Value::String(step.result.clone()));
    ok_reply(val)
}
