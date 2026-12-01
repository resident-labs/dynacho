use std::sync::{Arc, Mutex};
use std::time::Duration;

use nacho_contracts::llm::{ChatMessage, CompleteReq, ModelConfig};
use nacho_contracts::storage::KvPutReq;
use nacho_contracts::{services, topics};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};

use crate::quota::{AdmissionConfig, QuotaRouter};
use crate::refresh::{RefreshConfig, RefreshManager};
use crate::store::{NewAccount, PoolStore, SecretString, TokenGrant, Vendor};
use crate::stream_draft::{STREAM_NS, StreamContext, StreamDraft};
use crate::vendor::{VendorAdapter, VendorRegistry};
use crate::{DynaModelPoolPlugin, SERVICE_NAME};

#[derive(Default)]
pub(crate) struct KernelLog {
    puts: Mutex<Vec<(String, String, Value)>>,
    events: Mutex<Vec<(String, Value)>>,
}

impl KernelLog {
    pub(crate) fn puts(&self) -> Vec<(String, String, Value)> {
        self.puts.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn events_on(&self, topic: &str) -> Vec<Value> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(seen, _)| seen == topic)
            .map(|(_, value)| value.clone())
            .collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.puts().is_empty()
            && self
                .events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
    }
}

pub(crate) struct FakeStorage(pub(crate) Arc<KernelLog>);

impl PluginInstance for FakeStorage {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.storage".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::STORAGE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(services::STORAGE)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if service != services::STORAGE {
                return Err(KernelError::ServiceNotFound(service.to_owned()));
            }
            if method != "kv_put" {
                return Err(KernelError::plugin("unknown_method", method));
            }
            let req: KvPutReq = input.parse_json()?;
            self.0.puts.lock().unwrap_or_else(|e| e.into_inner()).push((
                req.namespace,
                req.key,
                req.value,
            ));
            Payload::json(&Value::Null)
        })
    }
}

pub(crate) struct EventRecorder(pub(crate) Arc<KernelLog>);

impl PluginInstance for EventRecorder {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.event_recorder".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.subscribe(topics::AGENT_DELTA)?;
            ctx.subscribe(topics::UI_UPDATED)?;
            Ok(())
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let value: Value = data.parse_json()?;
            self.0
                .events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((topic.to_owned(), value));
            Ok(())
        })
    }
}

pub(crate) struct CtxCapture(pub(crate) StreamContext);

impl PluginInstance for CtxCapture {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.ctx_capture".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.0.set(ctx);
            Ok(())
        })
    }
}

pub(crate) async fn mount_kernel(log: &Arc<KernelLog>) -> Kernel {
    let kernel = Kernel::new();
    kernel
        .register_plugin(Arc::new(FakeStorage(Arc::clone(log))), Payload::empty())
        .await
        .unwrap();
    kernel
        .register_plugin(Arc::new(EventRecorder(Arc::clone(log))), Payload::empty())
        .await
        .unwrap();
    kernel
}

pub(crate) async fn capture_context(kernel: &Kernel) -> StreamContext {
    let cell = StreamContext::new();
    kernel
        .register_plugin(Arc::new(CtxCapture(cell.clone())), Payload::empty())
        .await
        .unwrap();
    cell
}

pub(crate) fn pool_with(
    vendor: Vendor,
    adapters: Vec<Arc<dyn VendorAdapter>>,
) -> DynaModelPoolPlugin {
    let store = Arc::new(PoolStore::in_memory().unwrap());
    let id = format!("acc-{vendor:?}");
    store
        .stage_account(
            NewAccount {
                id: id.clone(),
                vendor,
                label: id.clone(),
                identity: "pool@example.com".to_owned(),
                grant: TokenGrant {
                    access_token: SecretString::new("secret-access"),
                    refresh_token: SecretString::new("secret-refresh"),
                    expires_at: 9_000_000_000,
                },
                vendor_meta_json: "{}".to_owned(),
            },
            1_000,
        )
        .unwrap();
    store.activate_account(&id, 1_001).unwrap();
    let mut registry = VendorRegistry::new();
    for adapter in adapters {
        registry.register(adapter);
    }
    DynaModelPoolPlugin::with_parts(
        Arc::clone(&store),
        Arc::new(RefreshManager::new(
            Arc::clone(&store),
            RefreshConfig::default(),
        )),
        Arc::new(QuotaRouter::new(
            Arc::clone(&store),
            AdmissionConfig::default(),
        )),
        registry,
    )
}

pub(crate) fn complete_req(model: &str, session_id: &str) -> CompleteReq {
    CompleteReq {
        config: ModelConfig {
            provider: SERVICE_NAME.to_owned(),
            model: model.to_owned(),
            base_url: None,
            api_key: None,
            max_tokens: Some(4096),
            reasoning_effort: None,
        },
        messages: vec![ChatMessage {
            role: "user".to_owned(),
            content: "hi".to_owned(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }],
        tools: Vec::new(),
        stream_session_id: Some(session_id.to_owned()),
    }
}

pub(crate) fn stream_updates(log: &KernelLog) -> Vec<Value> {
    log.events_on(topics::UI_UPDATED)
        .into_iter()
        .filter(|event| event["kind"] == "stream")
        .collect()
}

#[tokio::test]
async fn draft_writes_the_first_delta_at_once_then_throttles_until_finish() {
    let log = Arc::new(KernelLog::default());
    let kernel = mount_kernel(&log).await;
    let cell = capture_context(&kernel).await;
    let mut draft = StreamDraft::new(&cell, Some("sess-1")).with_interval(Duration::from_secs(600));

    draft.push("Hel");
    draft.tick().await;
    draft.push("lo ");
    draft.tick().await;
    draft.push("world");
    draft.tick().await;
    assert_eq!(draft.text(), "Hello world");
    assert_eq!(log.puts().len(), 1);
    draft.finish().await;
    draft.finish().await;

    let puts = log.puts();
    assert_eq!(puts.len(), 2);
    assert_eq!(puts[0].0, STREAM_NS);
    assert_eq!(puts[0].1, "sess-1");
    assert_eq!(puts[0].2, json!("Hel"));
    assert_eq!(puts[1].2, json!("Hello world"));

    let deltas = log.events_on(topics::AGENT_DELTA);
    assert_eq!(deltas.len(), 2);
    assert_eq!(
        deltas[0],
        json!({ "session_id": "sess-1", "delta": "Hel", "text": "Hel" })
    );
    assert_eq!(
        deltas[1],
        json!({ "session_id": "sess-1", "delta": "lo world", "text": "Hello world" })
    );
    let updates = stream_updates(&log);
    assert_eq!(updates.len(), 2);
    assert_eq!(
        updates[0],
        json!({ "kind": "stream", "session_id": "sess-1" })
    );
}

#[tokio::test]
async fn draft_without_interval_writes_every_non_empty_tick() {
    let log = Arc::new(KernelLog::default());
    let kernel = mount_kernel(&log).await;
    let cell = capture_context(&kernel).await;
    let mut draft = StreamDraft::new(&cell, Some("sess-2")).with_interval(Duration::ZERO);

    draft.tick().await;
    draft.push("a");
    draft.tick().await;
    draft.tick().await;
    draft.push("");
    draft.tick().await;
    draft.push("b");
    draft.tick().await;
    draft.finish().await;

    let puts = log.puts();
    let texts: Vec<&Value> = puts.iter().map(|(_, _, value)| value).collect();
    assert_eq!(texts, [&json!("a"), &json!("ab")]);
}

#[tokio::test]
async fn draft_without_session_or_mounted_context_writes_nothing() {
    let log = Arc::new(KernelLog::default());
    let kernel = mount_kernel(&log).await;
    let cell = capture_context(&kernel).await;

    let mut anonymous = StreamDraft::new(&cell, Some("  ")).with_interval(Duration::ZERO);
    anonymous.push("x");
    anonymous.tick().await;
    anonymous.finish().await;
    assert_eq!(anonymous.text(), "");

    let mut orphan =
        StreamDraft::new(&StreamContext::new(), Some("sess-3")).with_interval(Duration::ZERO);
    orphan.push("y");
    orphan.tick().await;
    orphan.finish().await;
    assert_eq!(orphan.text(), "y");
    assert!(log.is_empty());
}
