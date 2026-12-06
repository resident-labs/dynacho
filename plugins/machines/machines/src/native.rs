use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use dyna_machines_contracts::{
    EnrollMachineReq, EnrollMachineRes, ExecShellReq, ExecShellRes, GetMachineReq, GetMachineRes,
    ListMachinesRes, METHOD_ENROLL, METHOD_EXEC_SHELL, METHOD_GET, METHOD_LIST, METHOD_PROBE,
    METHOD_REMOVE, METHOD_SET_STATE, MachineRecord, MachineState, ProbeMachineReq, ProbeMachineRes,
    RemoveMachineReq, SetMachineStateReq, TOPIC_MACHINES_UPDATED,
};
use nacho_contracts::topics;
use nacho_contracts::ui::UiActionReq;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::json;
use tokio::sync::{Mutex as AsyncMutex, watch};

use crate::manifest::{ID, PROVIDES, REQUIRES, SERVICE, VERSION};
use crate::settings::{self, SettingsUi};
use crate::ssh::{ExecParams, SshBinaries, SshTransport};
use crate::store;
use crate::validate::{
    new_enrollment_id, validate_enrollment, validate_enrollment_id, validate_exec_command,
    validate_exec_cwd,
};

pub struct DynaMachinesNativePlugin {
    ctx: Mutex<Option<Context>>,
    transport: SshTransport,
    ui: SettingsUi,
    gates: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    exec_cancels: Mutex<HashMap<String, watch::Sender<bool>>>,
    unmounted_tx: watch::Sender<bool>,
}

impl Default for DynaMachinesNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl DynaMachinesNativePlugin {
    pub fn new() -> Self {
        Self::with_ssh_binaries(SshBinaries::default())
    }

    pub fn with_ssh_binaries(binaries: SshBinaries) -> Self {
        let (unmounted_tx, _) = watch::channel(true);
        Self {
            ctx: Mutex::new(None),
            transport: SshTransport::new(binaries),
            ui: SettingsUi::default(),
            gates: Mutex::new(HashMap::new()),
            exec_cancels: Mutex::new(HashMap::new()),
            unmounted_tx,
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        if *self.unmounted_tx.borrow() {
            return Err(KernelError::plugin("not_mounted", "dyna.machines is not mounted"));
        }
        self.ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.machines is not mounted"))
    }

    fn gate(&self, enrollment_id: &str) -> Arc<AsyncMutex<()>> {
        let mut map = self.gates.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(enrollment_id.to_owned())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    fn exec_cancel_rx(&self, enrollment_id: &str) -> watch::Receiver<bool> {
        let mut map = self.exec_cancels.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(enrollment_id.to_owned())
            .or_insert_with(|| watch::channel(false).0)
            .subscribe()
    }

    fn set_exec_cancel(&self, enrollment_id: &str, cancelled: bool) {
        let mut map = self.exec_cancels.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(enrollment_id.to_owned())
            .or_insert_with(|| watch::channel(cancelled).0)
            .send_replace(cancelled);
    }

    pub(crate) async fn enroll(&self, req: EnrollMachineReq) -> Result<EnrollMachineRes, KernelError> {
        let ctx = self.context()?;
        let valid = validate_enrollment(req)?;
        let enrollment_id = new_enrollment_id()?;
        if store::get_machine(&ctx, &enrollment_id).await?.is_some() {
            return Err(KernelError::plugin(
                "id_collision",
                "generated enrollment_id already exists",
            ));
        }
        let record = MachineRecord {
            enrollment_id,
            slug: valid.slug,
            label: valid.label,
            state: valid.state,
            exec_ssh: valid.exec_ssh,
        };
        store::put_machine(&ctx, &record).await?;
        emit_updated(&ctx, "enrolled", &record.enrollment_id).await;
        Ok(EnrollMachineRes { record })
    }

    pub(crate) async fn list(&self) -> Result<ListMachinesRes, KernelError> {
        let ctx = self.context()?;
        let machines = store::list_machine_views(&ctx).await?;
        Ok(ListMachinesRes { machines })
    }

    pub(crate) async fn get(&self, req: GetMachineReq) -> Result<GetMachineRes, KernelError> {
        let ctx = self.context()?;
        let enrollment_id = validate_enrollment_id(&req.enrollment_id)?;
        let machine = store::get_machine_view(&ctx, &enrollment_id).await?;
        Ok(GetMachineRes { machine })
    }

    pub(crate) async fn set_state(
        &self,
        req: SetMachineStateReq,
    ) -> Result<MachineRecord, KernelError> {
        let enrollment_id = validate_enrollment_id(&req.enrollment_id)?;
        if req.state == MachineState::Disabled {
            self.set_exec_cancel(&enrollment_id, true);
        }
        let gate = self.gate(&enrollment_id);
        let _guard = gate.lock().await;
        let ctx = self.context()?;
        let Some(mut record) = store::get_machine(&ctx, &enrollment_id).await? else {
            return Err(KernelError::plugin("not_found", "machine not found"));
        };
        record.state = req.state;
        store::put_machine(&ctx, &record).await?;
        if req.state == MachineState::Active {
            self.set_exec_cancel(&enrollment_id, false);
        }
        emit_updated(&ctx, "state_changed", &enrollment_id).await;
        Ok(record)
    }

    pub(crate) async fn remove(&self, req: RemoveMachineReq) -> Result<(), KernelError> {
        let enrollment_id = validate_enrollment_id(&req.enrollment_id)?;
        self.set_exec_cancel(&enrollment_id, true);
        let gate = self.gate(&enrollment_id);
        let _guard = gate.lock().await;
        let ctx = self.context()?;
        store::delete_machine(&ctx, &enrollment_id).await?;
        self.exec_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&enrollment_id);
        emit_updated(&ctx, "removed", &enrollment_id).await;
        Ok(())
    }

    pub(crate) async fn probe(&self, req: ProbeMachineReq) -> Result<ProbeMachineRes, KernelError> {
        let cancel_rx = self.unmounted_tx.subscribe();
        if *cancel_rx.borrow() {
            return Err(KernelError::plugin("not_mounted", "dyna.machines is not mounted"));
        }
        let enrollment_id = validate_enrollment_id(&req.enrollment_id)?;
        let gate = self.gate(&enrollment_id);
        let _guard = gate.lock().await;
        if *cancel_rx.borrow() {
            return Err(KernelError::plugin("not_mounted", "dyna.machines is unmounted"));
        }
        let ctx = self.context()?;
        let Some(record) = store::get_machine(&ctx, &enrollment_id).await? else {
            return Err(KernelError::plugin("not_found", "machine not found"));
        };
        if *cancel_rx.borrow() {
            return Err(KernelError::plugin("not_mounted", "dyna.machines is unmounted"));
        }
        ensure_active(record.state)?;
        let Some(probe) = self
            .transport
            .probe_machine(&record, now_unix_ms(), cancel_rx.clone())
            .await
        else {
            return Err(KernelError::plugin("not_mounted", "dyna.machines is unmounted"));
        };
        if *cancel_rx.borrow() {
            return Err(KernelError::plugin("not_mounted", "dyna.machines is unmounted"));
        }
        store::put_probe(&ctx, &enrollment_id, &probe).await?;
        emit_updated(&ctx, "probed", &enrollment_id).await;
        Ok(ProbeMachineRes { probe })
    }

    pub(crate) async fn exec_shell(&self, req: ExecShellReq) -> Result<ExecShellRes, KernelError> {
        let cancel_rx = self.unmounted_tx.subscribe();
        if *cancel_rx.borrow() {
            return Err(KernelError::plugin("not_mounted", "dyna.machines is not mounted"));
        }
        let enrollment_id = validate_enrollment_id(&req.enrollment_id)?;
        let command = validate_exec_command(&req.command)?;
        let cwd = validate_exec_cwd(req.cwd)?;
        let gate = self.gate(&enrollment_id);
        let Ok(_guard) = gate.try_lock() else {
            return Err(KernelError::plugin("machine_busy", "machine is busy"));
        };
        if *cancel_rx.borrow() {
            return Err(KernelError::plugin("not_mounted", "dyna.machines is unmounted"));
        }
        let ctx = self.context()?;
        let Some(record) = store::get_machine(&ctx, &enrollment_id).await? else {
            return Err(KernelError::plugin("not_found", "machine not found"));
        };
        if *cancel_rx.borrow() {
            return Err(KernelError::plugin("not_mounted", "dyna.machines is unmounted"));
        }
        ensure_active(record.state)?;
        if !record.exec_ssh.matches_peer(&req.expected_peer) {
            return Err(KernelError::plugin(
                "peer_mismatch",
                "enrolled machine SSH target does not match expected_peer",
            ));
        }
        let exec_cancel_rx = self.exec_cancel_rx(&enrollment_id);
        let params = ExecParams {
            command: &command,
            cwd: cwd.as_deref(),
            timeout_ms: req.timeout_ms,
            max_output_bytes: req.max_output_bytes,
        };
        self.transport
            .exec_shell(&record, &params, cancel_rx, exec_cancel_rx)
            .await
    }

    pub(crate) async fn emit_ui_updated(&self) {
        if let Ok(ctx) = self.context()
            && let Ok(payload) = Payload::json(&json!({ "kind": "machines.ui", "plugin_id": ID }))
        {
            let _ = ctx.emit(topics::UI_UPDATED, payload).await;
        }
    }

    async fn dispatch(
        &self,
        service: &str,
        method: &str,
        input: Payload,
    ) -> Result<Payload, KernelError> {
        if service != SERVICE {
            return Err(KernelError::ServiceNotFound(service.to_owned()));
        }
        match method {
            METHOD_ENROLL => Payload::json(&self.enroll(input.parse_json()?).await?),
            METHOD_LIST => Payload::json(&self.list().await?),
            METHOD_GET => Payload::json(&self.get(input.parse_json()?).await?),
            METHOD_SET_STATE => Payload::json(&self.set_state(input.parse_json()?).await?),
            METHOD_REMOVE => {
                self.remove(input.parse_json()?).await?;
                Payload::json(&json!({ "ok": true }))
            }
            METHOD_PROBE => Payload::json(&self.probe(input.parse_json()?).await?),
            METHOD_EXEC_SHELL => Payload::json(&self.exec_shell(input.parse_json()?).await?),
            "render_ui" => {
                let surface = settings::render_surface(self, &self.ui, input).await?;
                Payload::json(&surface)
            }
            "ui_action" => {
                let req: UiActionReq = input.parse_json()?;
                let res = settings::handle_action(self, &self.ui, req).await;
                Payload::json(&res)
            }
            other => Err(KernelError::plugin(
                "unknown_method",
                format!("unknown method '{other}' on {SERVICE}"),
            )),
        }
    }
}

impl PluginInstance for DynaMachinesNativePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: PROVIDES.iter().map(|s| (*s).to_owned()).collect(),
            requires: REQUIRES.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(SERVICE)?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx.clone());
            self.unmounted_tx.send_replace(false);
            settings::register(&ctx).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.unmounted_tx.send_replace(true);
            let gates: Vec<Arc<AsyncMutex<()>>> = self
                .gates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .values()
                .cloned()
                .collect();
            for gate in gates {
                let _ = gate.lock().await;
            }
            let ctx = self.ctx.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(ctx) = ctx {
                settings::unregister(&ctx).await;
            }
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move { self.dispatch(service, method, input).await })
    }
}

fn ensure_active(state: MachineState) -> Result<(), KernelError> {
    match state {
        MachineState::Active => Ok(()),
        MachineState::Draining => Err(KernelError::plugin("machine_draining", "machine is draining")),
        MachineState::Disabled => Err(KernelError::plugin("machine_disabled", "machine is disabled")),
    }
}

async fn emit_updated(ctx: &Context, reason: &str, enrollment_id: &str) {
    if let Ok(payload) = Payload::json(&json!({
        "reason": reason,
        "enrollment_id": enrollment_id,
    })) {
        let _ = ctx.emit(TOPIC_MACHINES_UPDATED, payload).await;
    }
    if let Ok(payload) = Payload::json(&json!({
        "kind": format!("machines.{reason}"),
        "plugin_id": ID,
    })) {
        let _ = ctx.emit(topics::UI_UPDATED, payload).await;
    }
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
