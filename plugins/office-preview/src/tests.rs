#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::DynaOfficePreviewNativePlugin;
use crate::manifest::{
    ID, MEDIA_VIEWER_SERVICE, OFFICE_EXTENSIONS, OFFICE_MIME_TYPES, PREVIEW_URL,
};

struct MockMediaViewer {
    calls: Arc<Mutex<Vec<(String, Value)>>>,
}

impl PluginInstance for MockMediaViewer {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "mock.media-viewer".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![MEDIA_VIEWER_SERVICE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(MEDIA_VIEWER_SERVICE)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let value: Value = input.parse_json()?;
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), value));
            Payload::json(&json!({ "ok": true }))
        })
    }
}

#[tokio::test]
async fn registers_and_unregisters_office_previewer_when_media_viewer_is_mounted() {
    let kernel = Kernel::new();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mock = Arc::new(MockMediaViewer {
        calls: Arc::clone(&calls),
    });
    kernel
        .register_plugin(mock, Payload::empty())
        .await
        .unwrap();

    let plugin = Arc::new(DynaOfficePreviewNativePlugin::new());
    kernel
        .register_plugin(plugin, Payload::empty())
        .await
        .unwrap();

    {
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, "register_previewer");
        assert_eq!(recorded[0].1["plugin_id"], ID);
        assert_eq!(recorded[0].1["preview_url"], PREVIEW_URL);
        assert_eq!(recorded[0].1["extensions"], json!(OFFICE_EXTENSIONS));
        assert_eq!(recorded[0].1["mime_types"], json!(OFFICE_MIME_TYPES));
    }

    kernel.unload(ID).await.unwrap();

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[1].0, "unregister_plugin");
    assert_eq!(recorded[1].1["plugin_id"], ID);
}

#[tokio::test]
async fn mounts_and_unmounts_cleanly_when_media_viewer_is_absent() {
    let kernel = Kernel::new();
    let plugin = Arc::new(DynaOfficePreviewNativePlugin::new());
    let id = kernel
        .register_plugin(plugin, Payload::empty())
        .await
        .unwrap();
    assert_eq!(id, ID);
    kernel.unload(ID).await.unwrap();
}
