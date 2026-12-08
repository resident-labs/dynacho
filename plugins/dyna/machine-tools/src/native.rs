use std::sync::Mutex;

use nacho_contracts::tools::InvokeToolReq;
use nacho_contracts::topics;
use nacho_contracts::ui::UiActionReq;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::json;

use crate::manifest::{
    ID, METHOD_INVOKE_TOOL, METHOD_LIST_ROOM_ELIGIBILITY, METHOD_SET_ROOM_ELIGIBILITY, PROVIDES,
    REQUIRES, SERVICE, TOPIC_OPS_CLASSIFY, VERSION,
};
use crate::models::{
    ListRoomEligibilityReq, ListRoomEligibilityRes, SetRoomEligibilityReq, SetRoomEligibilityRes,
};
use crate::policy;
use crate::settings;
use crate::store;
use crate::tool;

pub struct DynaMachineToolsNativePlugin {
    ctx: Mutex<Option<Context>>,
}

impl Default for DynaMachineToolsNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl DynaMachineToolsNativePlugin {
    pub fn new() -> Self {
        Self {
            ctx: Mutex::new(None),
        }
    }

    fn context(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.machine-tools is not mounted"))
    }

    pub(crate) async fn set_room_eligibility(
        &self,
        req: SetRoomEligibilityReq,
    ) -> Result<SetRoomEligibilityRes, KernelError> {
        let ctx = self.context()?;
        let room_id = store::validate_key_part("room_id", &req.room_id)?;
        let enrollment_id = store::validate_key_part("enrollment_id", &req.enrollment_id)?;
        store::set_eligibility(&ctx, &room_id, &enrollment_id, req.eligible).await?;
        if let Ok(payload) = Payload::json(&json!({
            "kind": "machine_tools.eligibility",
            "plugin_id": ID,
            "room_id": room_id,
            "enrollment_id": enrollment_id,
        })) {
            let _ = ctx.emit(topics::UI_UPDATED, payload).await;
        }
        Ok(SetRoomEligibilityRes {
            ok: true,
            room_id,
            enrollment_id,
            eligible: req.eligible,
        })
    }

    async fn list_room_eligibility(
        &self,
        req: ListRoomEligibilityReq,
    ) -> Result<ListRoomEligibilityRes, KernelError> {
        let ctx = self.context()?;
        let room_id = store::validate_key_part("room_id", &req.room_id)?;
        let enrollment_ids = store::list_eligible(&ctx, &room_id).await?;
        Ok(ListRoomEligibilityRes { enrollment_ids })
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
            METHOD_SET_ROOM_ELIGIBILITY => {
                Payload::json(&self.set_room_eligibility(input.parse_json()?).await?)
            }
            METHOD_LIST_ROOM_ELIGIBILITY => {
                Payload::json(&self.list_room_eligibility(input.parse_json()?).await?)
            }
            METHOD_INVOKE_TOOL => {
                let ctx = self.context()?;
                let req: InvokeToolReq = input.parse_json()?;
                Payload::json(&tool::invoke(&ctx, req).await)
            }
            "render_ui" => {
                let ctx = self.context()?;
                Payload::json(&settings::render_surface(&ctx, input).await?)
            }
            "ui_action" => {
                let req: UiActionReq = input.parse_json()?;
                Payload::json(&settings::handle_action(self, req).await)
            }
            other => Err(KernelError::plugin(
                "unknown_method",
                format!("unknown method '{other}' on {SERVICE}"),
            )),
        }
    }
}

impl PluginInstance for DynaMachineToolsNativePlugin {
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
            let _ = ctx.intercept(TOPIC_OPS_CLASSIFY, 0)?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx.clone());
            tool::register(&ctx).await;
            settings::register(&ctx).await;
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let ctx = self.ctx.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(ctx) = ctx {
                settings::unregister(&ctx).await;
                tool::unregister(&ctx).await;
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

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != TOPIC_OPS_CLASSIFY {
                return Ok(InterceptOutcome::Pass(data));
            }
            let ctx = self.context()?;
            policy::classify(&ctx, data).await
        })
    }
}
