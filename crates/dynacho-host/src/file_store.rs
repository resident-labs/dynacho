use std::path::PathBuf;

use nacho_contracts::{file_store::ResolveForSessionRes, services};
use nacho_file_store_local::FileStoreLocalNativePlugin;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};

pub(crate) struct DynachoFileStore(FileStoreLocalNativePlugin);

impl DynachoFileStore {
    pub(crate) fn new(root_dir: PathBuf, staging_dir: PathBuf) -> Self {
        Self(FileStoreLocalNativePlugin::new(root_dir, staging_dir))
    }
}

impl PluginInstance for DynachoFileStore {
    fn describe(&self) -> Manifest {
        self.0.describe()
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        self.0.mount(ctx, config)
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        self.0.unmount()
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let result = self.0.invoke_service(service, method, input);
        if (service, method) != (services::FILE_STORE, "resolve_for_session") {
            return result;
        }
        Box::pin(async move {
            let mut resolved: ResolveForSessionRes = result.await?.parse_json()?;
            resolved.session_path = None;
            Payload::json(&resolved)
        })
    }
}
