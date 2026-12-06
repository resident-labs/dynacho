use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use dyna_machines_contracts::{
    EnrollMachineReq, EnrollMachineRes, GetMachineReq, GetMachineRes, ListMachinesRes,
    METHOD_ENROLL, METHOD_GET, METHOD_LIST, METHOD_PROBE, METHOD_REMOVE, METHOD_SET_STATE,
    MachineRecord, MachineState, ProbeMachineReq, ProbeMachineRes, RemoveMachineReq,
    SetMachineStateReq, TOPIC_MACHINES_UPDATED,
};
use nacho_contracts::topics;
use nacho_contracts::ui::UiActionReq;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::json;

use crate::manifest::{ID, PROVIDES, REQUIRES, SERVICE, VERSION};
use crate::settings::{self, SettingsUi};
use crate::ssh::{SshBinaries, SshTransport};
use crate::store;
use crate::validate::{new_enrollment_id, validate_enrollment, validate_enrollment_id};

pub struct DynaMachinesNativePlugin {
    ctx: Mutex<Option<Context>>,
    transport: SshTransport,
    ui: SettingsUi,
}

impl DynaMachinesNativePlugin {
    pub fn new(socket_dir: PathBuf) -> Self {
        Self::with_ssh_binaries(socket_dir, SshBinaries::default())
    }

    pub fn with_ssh_binaries(socket_dir: PathBuf, binaries: SshBinaries) -> Self {
        Self {
            ctx: Mutex::new(None),
            transport: SshTransport::new(socket_dir, binaries),
            ui: SettingsUi::default(),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.machines is not mounted"))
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
        let ctx = self.context()?;
        let enrollment_id = validate_enrollment_id(&req.enrollment_id)?;
        let Some(mut record) = store::get_machine(&ctx, &enrollment_id).await? else {
            return Err(KernelError::plugin("not_found", "machine not found"));
        };
        record.state = req.state;
        store::put_machine(&ctx, &record).await?;
        if req.state == MachineState::Disabled {
            self.transport.retire_machine(&enrollment_id).await;
        }
        emit_updated(&ctx, "state_changed", &enrollment_id).await;
        Ok(record)
    }

    pub(crate) async fn remove(&self, req: RemoveMachineReq) -> Result<(), KernelError> {
        let ctx = self.context()?;
        let enrollment_id = validate_enrollment_id(&req.enrollment_id)?;
        self.transport.retire_machine(&enrollment_id).await;
        store::delete_machine(&ctx, &enrollment_id).await?;
        emit_updated(&ctx, "removed", &enrollment_id).await;
        Ok(())
    }

    pub(crate) async fn probe(&self, req: ProbeMachineReq) -> Result<ProbeMachineRes, KernelError> {
        let ctx = self.context()?;
        let enrollment_id = validate_enrollment_id(&req.enrollment_id)?;
        let Some(record) = store::get_machine(&ctx, &enrollment_id).await? else {
            return Err(KernelError::plugin("not_found", "machine not found"));
        };
        if record.state == MachineState::Disabled {
            return Err(KernelError::plugin(
                "machine_disabled",
                "machine is disabled",
            ));
        }
        let probe = self.transport.probe_machine(&record, now_unix_ms()).await;
        store::put_probe(&ctx, &enrollment_id, &probe).await?;
        emit_updated(&ctx, "probed", &enrollment_id).await;
        Ok(ProbeMachineRes { probe })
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
            settings::register(&ctx).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.transport.retire_all().await;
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
