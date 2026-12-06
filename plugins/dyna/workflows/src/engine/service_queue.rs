use std::sync::{Arc, Weak};
use std::time::Duration;

use dyna_workflows_core::{
    BoxFuture, CancelFlag, ClaimRequest, HandlerEvent, LEASE_RENEW_MS, RuntimeError, ScriptRequest,
    ServiceEventRow, ServiceMode, WorkflowRunRecord, WorkflowState, ack_service_event,
    claim_service_events, renew_service_lease,
};

use super::bridge::{RunBridge, RunBridgeMeta};
use super::{CancelOnDrop, HANDLER_POLL_MS, WorkflowEngine, lease_delay};
use crate::host::Host;
use crate::integrations;
use crate::store;

impl WorkflowEngine {
    pub(crate) fn pump_service_queue<'a>(
        self: &'a Arc<Self>,
        host: Arc<dyn Host>,
        sub_id: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(self.claim_and_spawn(host, sub_id))
    }

    async fn claim_and_spawn(self: &Arc<Self>, host: Arc<dyn Host>, sub_id: &str) {
        let lock = self.queue_lock(sub_id);
        let _guard = lock.lock().await;
        let now = host.now_ms();
        let _ = store::ingest_wfq_events(&*host, sub_id, now).await;
        let Ok(Some(run_id)) = store::get_run_by_sub(&*host, sub_id).await else {
            return;
        };
        let Ok(Some(run_v)) = store::get_run(&*host, &run_id).await else {
            return;
        };
        let Some(boot_id) = self.boot_id(&run_id) else {
            return;
        };
        if run_v.state != WorkflowState::Running {
            return;
        }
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
        self.report_poisoned_rows(&*host, &run_v, outcome.poisoned)
            .await;
        for row in outcome.claimed {
            let engine = Arc::clone(self);
            let (host, run) = (Arc::clone(&host), run_v.clone());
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
        poisoned: Vec<ServiceEventRow>,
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
        let ServiceDispatch {
            sub_id,
            boot_id,
            row,
        } = dispatch;
        let run_cancel = self
            .active_runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&run.id)
            .map(|h| h.run_cancel.clone())
            .unwrap_or_default();
        let vm_cancel = CancelFlag::new();
        let _stop_vm = CancelOnDrop(vm_cancel.clone());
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
        let (res, end) = {
            let exec = self.runtime.execute(req, bridge, vm_cancel.clone());
            tokio::pin!(exec);
            tokio::select! {
                res = &mut exec => (res, RowEnd::Finished),
                end = self.guard_row(&*host, (&sub_id, row.row_id), &run_cancel) => {
                    vm_cancel.cancel();
                    ((&mut exec).await, end)
                }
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
        let acked = store::update_service_queue(&*host, sub_id, |q| {
            ack_service_event(&mut q.rows, row_id, &self.owner)
        })
        .await;
        if !matches!(acked, Ok(Some(_))) {
            return;
        }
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
}

enum RowEnd {
    Finished,
    RunCancelled,
    LeaseLost,
    Deadline,
}

struct ServiceDispatch {
    sub_id: String,
    boot_id: String,
    row: ServiceEventRow,
}

fn build_service_request(
    run: &WorkflowRunRecord,
    boot_id: &str,
    row: &ServiceEventRow,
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
