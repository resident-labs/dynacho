use std::sync::{Arc, Weak};

use dyna_rooms::{
    AttachmentImport, AttachmentImportResult, AttachmentTransfer, DynaRoomsNativePlugin,
};
use dyna_session_contracts::ComputeReady;
use nacho_contracts::compute::{
    ComputeEnsureReq, ComputeEnsureRes, ComputeProvider, ComputeTier, ListComputeProvidersRes,
    ProviderAdmission, SessionComputeReq, SessionComputeRes,
};
use nacho_contracts::services;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, KernelError, Manifest, Payload, PluginInstance,
};
use nacho_runtime_cloudflare::{ImportFileReq, RuntimeCloudflareNativePlugin};

#[derive(Clone)]
pub(crate) struct NativeRoute {
    plugin: String,
    service: String,
    id: String,
}

impl NativeRoute {
    pub(crate) fn from_manifest(manifest: Manifest) -> Option<Self> {
        let mut compute = manifest
            .provides
            .into_iter()
            .filter(|s| s.starts_with("service.compute."));
        let service = compute.next()?;
        let id = service.strip_prefix("service.compute.")?.to_owned();
        (compute.next().is_none() && !id.trim().is_empty()).then_some(Self {
            plugin: manifest.id,
            service,
            id,
        })
    }

    fn matches(&self, id: &str, service: &str) -> bool {
        id == self.id && service == self.service
    }

    pub(crate) async fn can_offer(
        &self,
        ctx: &Context,
        session_id: &str,
    ) -> Result<bool, KernelError> {
        let req = SessionComputeReq {
            session_id: session_id.to_owned(),
        };
        let binding: SessionComputeRes = ctx
            .call_service(
                services::COMPUTE,
                "get_session_compute",
                Payload::json(&req)?,
            )
            .await?
            .parse_json()?;
        let pool: ListComputeProvidersRes = ctx
            .call_service(services::COMPUTE, "list", Payload::empty())
            .await?
            .parse_json()?;
        Ok(binding.session_id == session_id && self.supported_route(&binding, &pool))
    }

    fn supported(&self, provider: &ComputeProvider) -> bool {
        self.matches(&provider.id, &provider.service)
            && provider.tier >= ComputeTier::Container
            && provider.plugin_id == self.plugin
    }

    fn supported_route(&self, binding: &SessionComputeRes, pool: &ListComputeProvidersRes) -> bool {
        if let Some(pin) = &binding.pin {
            return pin.session_id == binding.session_id
                && self.matches(&pin.provider_id, &pin.service)
                && pool
                    .providers
                    .iter()
                    .any(|p| self.supported(p) && p.admission != ProviderAdmission::Unavailable);
        }
        let mut routes = pool.providers.iter().filter(|p| {
            p.admission == ProviderAdmission::Open
                && binding
                    .override_provider_id
                    .as_ref()
                    .is_none_or(|id| id == &p.id)
                && pool
                    .policy
                    .tiers
                    .iter()
                    .find(|t| t.provider_id == p.id)
                    .is_none_or(|t| t.enabled)
        });
        routes.next().is_some_and(|p| self.supported(p)) && routes.next().is_none()
    }
}

pub(crate) struct CloudflareAttachmentTransfer(pub(crate) Arc<RuntimeCloudflareNativePlugin>);

impl AttachmentTransfer for CloudflareAttachmentTransfer {
    fn import_if_absent<'a>(
        &'a self,
        req: AttachmentImport<'a>,
    ) -> BoxFuture<'a, AttachmentImportResult> {
        Box::pin(async move {
            let import = ImportFileReq {
                session_id: req.admitted.session_id.clone(),
                path: req.path.to_owned(),
                bytes: req.bytes,
                expected_generation: req.admitted.generation.clone(),
                expected_workspace_id: req.admitted.workspace_id.clone(),
            };
            match self.0.import_workspace_file(&import).await {
                Ok(receipt) if receipt.created => AttachmentImportResult::Created,
                Ok(_) => AttachmentImportResult::Identical,
                Err(KernelError::Plugin { code, .. }) => match code.as_str() {
                    "attachment_conflict" => AttachmentImportResult::Conflict,
                    "invalid_path" | "payload_too_large" | "import_failed" => {
                        AttachmentImportResult::FileFailed
                    }
                    _ => AttachmentImportResult::WorkspaceLost,
                },
                Err(_) => AttachmentImportResult::WorkspaceLost,
            }
        })
    }
}

pub(crate) struct AttachmentCompute {
    inner: Arc<RuntimeCloudflareNativePlugin>,
    rooms: Weak<DynaRoomsNativePlugin>,
    route: NativeRoute,
}

impl AttachmentCompute {
    pub(crate) fn new(
        inner: Arc<RuntimeCloudflareNativePlugin>,
        rooms: Weak<DynaRoomsNativePlugin>,
        route: NativeRoute,
    ) -> Self {
        Self {
            inner,
            rooms,
            route,
        }
    }

    async fn ensure(&self, input: Payload) -> Result<Payload, KernelError> {
        let mut req: ComputeEnsureReq = input.parse_json()?;
        let pending = match self.rooms.upgrade() {
            Some(rooms) => rooms
                .pending_attachment_batch(&req.session_id)
                .await?
                .map(|batch| (rooms, batch)),
            None => None,
        };
        let Some((rooms, batch)) = pending else {
            return self
                .inner
                .invoke_service(&self.route.service, "ensure", input)
                .await;
        };
        req.min_tier = req.min_tier.max(Some(ComputeTier::Container));
        let response = self
            .inner
            .invoke_service(&self.route.service, "ensure", Payload::json(&req)?)
            .await
            .map_err(|err| match err {
                KernelError::Plugin { code, .. } if code == "workspace_lost_unexpectedly" => {
                    KernelError::plugin(
                        code,
                        "The compute workspace was lost. Uncommitted work in compute is gone. Attachments are still pending for the next tool call.",
                    )
                }
                _ => admission_error(),
            })?;
        let ensured = response.parse_json().map_err(|_| admission_error())?;
        let ready = admitted(&self.route, ensured, &req.session_id).ok_or_else(admission_error)?;
        rooms.stage_attachment_batch(batch, &ready).await?;
        Ok(response)
    }
}

fn admission_error() -> KernelError {
    KernelError::plugin(
        "attachment_admission_failed",
        "Could not confirm the recipient's container workspace. Attachments are still pending; check compute placement before trying the tool again.",
    )
}

fn admitted(
    route: &NativeRoute,
    response: ComputeEnsureRes,
    session_id: &str,
) -> Option<ComputeReady> {
    let identity = |s: &String| {
        !s.is_empty() && s.trim() == s && s.bytes().all(|b| (0x20..=0x7e).contains(&b))
    };
    if response.session_id != session_id
        || !route.matches(&response.provider_id, &response.service)
        || response.tier != ComputeTier::Container
    {
        return None;
    }
    Some(ComputeReady {
        session_id: response.session_id,
        provider_id: response.provider_id,
        service: response.service,
        generation: response.generation.filter(identity)?,
        workspace_id: response.workspace_id.filter(identity)?,
    })
}

impl PluginInstance for AttachmentCompute {
    fn describe(&self) -> Manifest {
        self.inner.describe()
    }
    fn mount<'a>(
        &'a self,
        ctx: Context,
        config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        self.inner.mount(ctx, config)
    }
    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        self.inner.unmount()
    }
    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        if service == self.route.service && method == "ensure" {
            Box::pin(self.ensure(input))
        } else {
            self.inner.invoke_service(service, method, input)
        }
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

#[cfg(test)]
#[path = "attachment_delivery_tests.rs"]
mod tests;
