#![cfg(feature = "native")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use dyna_attachments::{
    AttachmentRef, DynaAttachmentsNativePlugin, ImportPathReq, PrepareTurnRes,
    ResolveForSessionReq, ResolveForSessionRes, SERVICE_ATTACHMENTS, SERVICE_FILE_STORE,
};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "dynacho-attachments-stock-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct PlainLocalFileStore {
    root: PathBuf,
    entries: Mutex<BTreeMap<String, ResolveForSessionRes>>,
}

impl PlainLocalFileStore {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            entries: Mutex::new(BTreeMap::new()),
        }
    }

    fn handle(&self, method: &str, input: Value) -> Result<Value, KernelError> {
        match method {
            "import_path" => self.import_path(input),
            "resolve_for_session" => self.resolve_for_session(input),
            _ => Err(KernelError::ServiceNotFound(format!("file_store.{method}"))),
        }
    }

    fn import_path(&self, input: Value) -> Result<Value, KernelError> {
        let req: ImportPathReq = serde_json::from_value(input)
            .map_err(|err| KernelError::plugin("invalid_json", err.to_string()))?;
        let bytes = fs::read(&req.path)
            .map_err(|err| KernelError::plugin("io_error", err.to_string()))?;
        let name = Path::new(&req.path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_owned();
        let mime_type = if name.ends_with(".png") {
            "image/png"
        } else {
            "text/markdown"
        }
        .to_owned();
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let id = format!("att_{seq:032x}");
        let dest_dir = self.root.join(&req.scope_id).join(&id);
        fs::create_dir_all(&dest_dir)
            .map_err(|err| KernelError::plugin("io_error", err.to_string()))?;
        let dest = dest_dir.join(&name);
        fs::write(&dest, &bytes)
            .map_err(|err| KernelError::plugin("io_error", err.to_string()))?;
        let host_path = dest.to_string_lossy().into_owned();
        let resolved = ResolveForSessionRes {
            session_path: host_path.clone(),
            host_path,
            name: name.clone(),
            mime_type: mime_type.clone(),
            size_bytes: bytes.len() as u64,
        };
        self.entries
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .insert(id.clone(), resolved);
        serde_json::to_value(AttachmentRef {
            id,
            name,
            mime_type,
            size_bytes: bytes.len() as u64,
        })
        .map_err(|err| KernelError::plugin("invalid_json", err.to_string()))
    }

    fn resolve_for_session(&self, input: Value) -> Result<Value, KernelError> {
        let req: ResolveForSessionReq = serde_json::from_value(input)
            .map_err(|err| KernelError::plugin("invalid_json", err.to_string()))?;
        let res = self
            .entries
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(&req.id)
            .cloned()
            .ok_or_else(|| KernelError::plugin("not_found", "attachment not found"))?;
        serde_json::to_value(res)
            .map_err(|err| KernelError::plugin("invalid_json", err.to_string()))
    }
}

impl PluginInstance for PlainLocalFileStore {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "mock.file-store-local".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![SERVICE_FILE_STORE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(SERVICE_FILE_STORE)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let res = if service == SERVICE_FILE_STORE {
            input.parse_json().and_then(|val| self.handle(method, val))
        } else {
            Err(KernelError::ServiceNotFound(service.to_owned()))
        };
        Box::pin(async move { Payload::json(&res?) })
    }
}

async fn attach_file(kernel: &Kernel, path: &Path) -> Result<AttachmentRef, KernelError> {
    kernel
        .call_service(
            SERVICE_ATTACHMENTS,
            "attach_from_session",
            Payload::json(&json!({
                "session_id": "thread_1",
                "scope_id": "thread_1",
                "path": path.to_string_lossy()
            }))?,
        )
        .await?
        .parse_json()
}

#[tokio::test]
async fn attachments_runs_on_stock_nacho_with_plain_local_file_store() -> Result<(), KernelError> {
    let dir = TempDir::new();
    let src_img = dir.path().join("diagram.png");
    let src_md = dir.path().join("notes.md");
    fs::write(&src_img, b"png-bytes").unwrap();
    fs::write(&src_md, b"# notes").unwrap();

    let kernel = Kernel::new();
    let local_store = Arc::new(PlainLocalFileStore::new(dir.path().join("store")));
    kernel.register_plugin(local_store, Payload::empty()).await?;
    kernel
        .register_plugin(Arc::new(DynaAttachmentsNativePlugin::new()), Payload::empty())
        .await?;

    let img_ref = attach_file(&kernel, &src_img).await?;
    let md_ref = attach_file(&kernel, &src_md).await?;
    let turn: PrepareTurnRes = kernel
        .call_service(
            SERVICE_ATTACHMENTS,
            "prepare_turn",
            Payload::json(&json!({
                "session_id": "thread_1",
                "attachments": [img_ref, md_ref],
                "supports_vision": true
            }))?,
        )
        .await?
        .parse_json()?;

    assert!(turn.prompt_suffix.starts_with("[Attachments: "));
    assert!(turn.prompt_suffix.contains("diagram.png (9 B, image/png)"));
    assert!(turn.prompt_suffix.contains("notes.md (7 B, text/markdown)"));
    assert_eq!(turn.images.len(), 1);
    assert_eq!(turn.images[0].name, "diagram.png");
    assert_eq!(turn.images[0].data_base64, STANDARD.encode(b"png-bytes"));
    Ok(())
}
