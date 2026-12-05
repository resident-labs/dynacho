use std::sync::{Arc, Mutex};

use dyna_accounts_contracts::{ACCOUNT_DELETE_CREDENTIALS, DeleteAccountCredentialsReq};
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::add_key::AddKeyRes;
use crate::http_client::{HttpClientError, HttpRequest, HttpResponse, HttpTransport};
use crate::store::Vendor;
use crate::test_support::TestHost;
use crate::usage_sync::MODEL_USAGE_SERVICE;
use crate::vendor::opencode_go::OpenCodeGoAdapter;
use crate::vendor::{StubVendorAdapter, VendorAdapter};

const GOOD_KEY: &str = "sk-opencode-go-sync-key-12345678";

struct OkTransport;

impl HttpTransport for OkTransport {
    fn send<'a>(
        &'a self,
        _req: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, HttpClientError>> {
        Box::pin(async move {
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: b"{}".to_vec(),
            })
        })
    }
}

#[derive(Default)]
struct RecordingModelUsagePlugin {
    calls: Mutex<Vec<(String, Value)>>,
}

impl RecordingModelUsagePlugin {
    fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().unwrap().clone()
    }
}

impl PluginInstance for RecordingModelUsagePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.model-usage".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![MODEL_USAGE_SERVICE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(MODEL_USAGE_SERVICE)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let method = method.to_owned();
        Box::pin(async move {
            let value: Value = if input.body.is_empty() {
                Value::Null
            } else {
                input.parse_json()?
            };
            self.calls.lock().unwrap().push((method, value));
            Payload::json(&json!({ "ok": true }))
        })
    }
}

#[tokio::test]
async fn add_key_and_delete_credentials_sync_to_model_usage() {
    let host = TestHost::new().await;
    let usage = Arc::new(RecordingModelUsagePlugin::default());
    host.kernel
        .register_plugin(
            Arc::clone(&usage) as Arc<dyn PluginInstance>,
            Payload::empty(),
        )
        .await
        .unwrap();
    let adapter = OpenCodeGoAdapter::new(
        Arc::new(OkTransport) as Arc<dyn HttpTransport>,
        "https://opencode.test",
    )
    .with_context(host.capture_context());
    let plugin = host
        .plugin(vec![
            Arc::new(StubVendorAdapter::new(Vendor::Codex)) as Arc<dyn VendorAdapter>,
            Arc::new(adapter) as Arc<dyn VendorAdapter>,
        ])
        .await;

    let added: AddKeyRes = plugin
        .invoke_service(
            crate::SERVICE_NAME,
            "add_key",
            Payload::json(&json!({
                "vendor": "opencode-go",
                "key": GOOD_KEY,
                "label": "Go Team"
            }))
            .unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap();

    let calls = usage.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "update_source");
    assert_eq!(
        calls[0].1["id"],
        format!("account:opencode-go:{}", added.account_id)
    );
    assert_eq!(calls[0].1["kind"], "open_code_go");
    assert_eq!(calls[0].1["api_key"], GOOD_KEY);

    let _ = plugin
        .invoke_service(
            crate::SERVICE_NAME,
            ACCOUNT_DELETE_CREDENTIALS,
            Payload::json(&DeleteAccountCredentialsReq {
                provider_id: Vendor::OpenCodeGo.provider_id().to_owned(),
                account_id: added.account_id.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap();

    let calls = usage.calls();
    assert!(calls.iter().any(|(m, v)| {
        m == "remove_source" && v["id"] == format!("account:opencode-go:{}", added.account_id)
    }));
}
