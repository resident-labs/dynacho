use std::sync::{Arc, Weak};
use std::time::Duration;

use dyna_workflows_core::{
    CancelFlag, LEASE_RENEW_MS, StepKind, StepState, WorkflowRunRecord, WorkflowState,
    WorkflowStepRecord,
};

use super::{WorkflowEngine, lease_delay};
use crate::host::Host;
use crate::integrations;
use crate::store;
use crate::workers::{self, StepExecCtx};

const RECENT_END_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

impl WorkflowEngine {
    pub(crate) async fn mount_recovery(self: &Arc<Self>, host: Arc<dyn Host>) {
        if let Ok(runs) = store::reconcile_runs(&*host).await {
            release_recent_holds(&*host, &runs).await;
        }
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
            RunClaim::Taken(run) => *run,
            RunClaim::Held { until_ms } => {
                self.retry_recovery_at(host, run_id, until_ms);
                return;
            }
            RunClaim::Skipped => return,
        };
        let tree_info = integrations::load_room_tree(&*host, &run.room_id)
            .await
            .ok();
        let max_workers = self.effective_max_workers(&*host, &run.room_id).await;
        let boot_id = store::generate_id("boot").unwrap_or_else(|_| "boot_recover".to_owned());
        let (vm_cancel, run_cancel) = self.ensure_active_handle(&run.id, max_workers, &boot_id);
        self.keep_run_lease(Arc::clone(&host), run.id.clone(), run_cancel.clone());
        self.reconcile_running_steps(
            Arc::clone(&host),
            &run,
            tree_info.as_ref(),
            run_cancel.clone(),
        )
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
            Ok(run) if taken => RunClaim::Taken(Box::new(run)),
            Ok(run)
                if run.state == WorkflowState::Running && run.lease.claimed_by != self.owner =>
            {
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

    pub(super) fn keep_run_lease(
        self: &Arc<Self>,
        host: Arc<dyn Host>,
        run_id: String,
        run_cancel: CancelFlag,
    ) {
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
                self.spawn_reattached_step(
                    Arc::clone(&host),
                    run.clone(),
                    step,
                    run_cancel.clone(),
                );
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
}

async fn release_recent_holds(host: &dyn Host, runs: &[WorkflowRunRecord]) {
    let cutoff = host.now_ms().saturating_sub(RECENT_END_WINDOW_MS);
    for run in runs {
        let ended_recently = run.ended_at_ms.is_some_and(|at| at >= cutoff);
        if run.state != WorkflowState::Running && ended_recently {
            integrations::release_workflow(host, &run.starter, &run.id).await;
        }
    }
}

enum RunClaim {
    Taken(Box<WorkflowRunRecord>),
    Held { until_ms: i64 },
    Skipped,
}

enum Renewal {
    Held,
    Lost,
    Ended,
}
