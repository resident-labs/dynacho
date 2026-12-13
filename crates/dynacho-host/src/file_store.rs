use std::path::PathBuf;
use std::sync::{Mutex, Weak};

use dyna_rooms::DynaRoomsNativePlugin;
use nacho_contracts::file_store::{ResolveForSessionReq, ResolveForSessionRes};
use nacho_contracts::services;
use nacho_file_store_local::FileStoreLocalNativePlugin;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};

use crate::attachment_delivery::NativeRoute;

pub(crate) struct DynachoFileStore {
    inner: FileStoreLocalNativePlugin,
    delivery: Option<(NativeRoute, Weak<DynaRoomsNativePlugin>)>,
    context: Mutex<Option<Context>>,
}

impl DynachoFileStore {
    pub(crate) fn new(
        root_dir: PathBuf,
        staging_dir: PathBuf,
        delivery: Option<(NativeRoute, Weak<DynaRoomsNativePlugin>)>,
    ) -> Self {
        Self {
            inner: FileStoreLocalNativePlugin::new(root_dir, staging_dir),
            delivery,
            context: Mutex::default(),
        }
    }

    async fn path(&self, req: ResolveForSessionReq) -> Option<String> {
        let (route, rooms) = self.delivery.as_ref()?;
        let rooms = rooms.upgrade()?;
        let ctx = self
            .context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        if !route
            .can_offer(&ctx, &req.session_id)
            .await
            .unwrap_or(false)
        {
            return None;
        }
        rooms
            .offer_attachment_path(&req.session_id, &req.id)
            .await
            .ok()
            .flatten()
    }
}

impl PluginInstance for DynachoFileStore {
    fn describe(&self) -> Manifest {
        self.inner.describe()
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.inner.mount(ctx.clone(), config).await?;
            if self.delivery.is_some() {
                *self.context.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
            }
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        self.context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.inner.unmount()
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        if (service, method) != (services::FILE_STORE, "resolve_for_session") {
            return self.inner.invoke_service(service, method, input);
        }
        Box::pin(async move {
            let req = self
                .delivery
                .as_ref()
                .map(|_| input.parse_json())
                .transpose()?;
            let mut resolved: ResolveForSessionRes = self
                .inner
                .invoke_service(service, method, input)
                .await?
                .parse_json()?;
            resolved.session_path = match req {
                Some(req) => self.path(req).await,
                None => None,
            };
            Payload::json(&resolved)
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        self.inner.on_event(topic, data)
    }
    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        self.inner.on_intercept(topic, data)
    }
}
