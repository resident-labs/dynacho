use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use nacho_contracts::llm::{ChatMessage, CompleteReq, ModelConfig};
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use nacho_contracts::{services, topics};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::Value;

use crate::DynaModelPoolPlugin;
use crate::context_cell::ContextCell;
use crate::quota::{AdmissionConfig, QuotaRouter};
use crate::refresh::{RefreshConfig, RefreshManager};
use crate::store::{NAMESPACE, NewAccount, PoolStore, SecretString, TokenGrant, Vendor};
use crate::stream_draft::STREAM_NS;
use crate::vendor::{VendorAdapter, VendorRegistry};

#[derive(Default)]
pub(crate) struct StorageLog {
    pub(crate) puts: Vec<(String, String, Value)>,
    pub(crate) deletes: Vec<(String, String)>,
    pub(crate) events: Vec<(String, Value)>,
}

#[derive(Default)]
pub(crate) struct KernelLog {
    log: Mutex<StorageLog>,
    fail_puts: AtomicBool,
}

impl KernelLog {
    pub(crate) fn puts(&self) -> Vec<(String, String, Value)> {
        self.lock().puts.clone()
    }

    pub(crate) fn puts_in(&self, namespace: &str) -> Vec<(String, String, Value)> {
        self.puts()
            .into_iter()
            .filter(|(seen, _, _)| seen == namespace)
            .collect()
    }

    pub(crate) fn deletes(&self) -> Vec<(String, String)> {
        self.lock().deletes.clone()
    }

    pub(crate) fn events_on(&self, topic: &str) -> Vec<Value> {
        self.lock()
            .events
            .iter()
            .filter(|(seen, _)| seen == topic)
            .map(|(_, value)| value.clone())
            .collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        let log = self.lock();
        log.puts.is_empty() && log.deletes.is_empty() && log.events.is_empty()
    }

    pub(crate) fn fail_puts(&self, fail: bool) {
        self.fail_puts.store(fail, Ordering::SeqCst);
    }

    pub(crate) fn failing_puts(&self) -> bool {
        self.fail_puts.load(Ordering::SeqCst)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StorageLog> {
        self.log.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub(crate) struct FakeStorage {
    pub(crate) log: Arc<KernelLog>,
    entries: Mutex<HashMap<(String, String), Value>>,
}

impl FakeStorage {
    pub(crate) fn new(log: Arc<KernelLog>) -> Self {
        Self {
            log,
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn locked(&self) -> MutexGuard<'_, HashMap<(String, String), Value>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn seed(&self, namespace: &str, key: &str, value: Value) {
        self.locked()
            .insert((namespace.to_owned(), key.to_owned()), value);
    }

    pub(crate) fn entries_in(&self, namespace: &str) -> Vec<(String, Value)> {
        let mut entries: Vec<(String, Value)> = self
            .locked()
            .iter()
            .filter(|((seen, _), _)| *seen == namespace)
            .map(|((_, key), value)| (key.clone(), value.clone()))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
    }

    pub(crate) fn keys_in(&self, namespace: &str) -> Vec<String> {
        self.entries_in(namespace)
            .into_iter()
            .map(|(key, _)| key)
            .collect()
    }

    fn call(&self, method: &str, input: Payload) -> Result<Payload, KernelError> {
        match method {
            "kv_get" => {
                let req: KvGetReq = input.parse_json()?;
                let value = self.locked().get(&(req.namespace, req.key)).cloned();
                Payload::json(&KvGetRes { value })
            }
            "kv_put" => {
                let req: KvPutReq = input.parse_json()?;
                if self.log.failing_puts() {
                    return Err(KernelError::plugin("disk_full", "simulated"));
                }
                self.log.lock().puts.push((
                    req.namespace.clone(),
                    req.key.clone(),
                    req.value.clone(),
                ));
                self.locked().insert((req.namespace, req.key), req.value);
                Ok(Payload::empty())
            }
            "kv_delete" => {
                let req: KvDeleteReq = input.parse_json()?;
                self.log
                    .lock()
                    .deletes
                    .push((req.namespace.clone(), req.key.clone()));
                self.locked().remove(&(req.namespace, req.key));
                Ok(Payload::empty())
            }
            "kv_list" => {
                let req: KvListReq = input.parse_json()?;
                let entries = self
                    .locked()
                    .iter()
                    .filter(|((namespace, key), _)| {
                        *namespace == req.namespace && key.starts_with(&req.prefix)
                    })
                    .map(|((_, key), value)| nacho_contracts::storage::KvEntry {
                        key: key.clone(),
                        value: value.clone(),
                    })
                    .collect();
                Payload::json(&KvListRes { entries })
            }
            other => Err(KernelError::plugin("unknown_method", other)),
        }
    }
}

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
            self.call(method, input)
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
            ctx.subscribe(crate::ACCOUNT_SWITCH_TOPIC)?;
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
            self.0.lock().events.push((topic.to_owned(), value));
            Ok(())
        })
    }
}

pub(crate) struct CtxCapture(pub(crate) ContextCell);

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

pub(crate) struct TestHost {
    pub(crate) kernel: Kernel,
    pub(crate) log: Arc<KernelLog>,
    pub(crate) storage: Arc<FakeStorage>,
    cell: ContextCell,
}

impl TestHost {
    pub(crate) async fn new() -> Self {
        Self::with_log(&Arc::new(KernelLog::default())).await
    }

    pub(crate) async fn with_log(log: &Arc<KernelLog>) -> Self {
        let kernel = Kernel::new();
        let storage = Arc::new(FakeStorage::new(Arc::clone(log)));
        let cell = ContextCell::new();
        kernel
            .register_plugin(
                Arc::clone(&storage) as Arc<dyn PluginInstance>,
                Payload::empty(),
            )
            .await
            .unwrap();
        kernel
            .register_plugin(Arc::new(EventRecorder(Arc::clone(log))), Payload::empty())
            .await
            .unwrap();
        kernel
            .register_plugin(Arc::new(CtxCapture(cell.clone())), Payload::empty())
            .await
            .unwrap();
        Self {
            kernel,
            log: Arc::clone(log),
            storage,
            cell,
        }
    }

    pub(crate) async fn mount_pool(&self, plugin: Arc<DynaModelPoolPlugin>) {
        self.kernel
            .register_plugin(plugin as Arc<dyn PluginInstance>, Payload::empty())
            .await
            .unwrap();
    }

    pub(crate) async fn plugin(
        &self,
        adapters: Vec<Arc<dyn VendorAdapter>>,
    ) -> Arc<DynaModelPoolPlugin> {
        let plugin = Arc::new(pool_with(adapters));
        self.mount_pool(Arc::clone(&plugin)).await;
        plugin
    }

    pub(crate) fn capture_context(&self) -> ContextCell {
        self.cell.clone()
    }

    pub(crate) fn seed(&self, key: &str, value: Value) {
        self.storage.seed(NAMESPACE, key, value);
    }

    pub(crate) fn value(&self, key: &str) -> Value {
        self.storage
            .entries_in(NAMESPACE)
            .into_iter()
            .find(|(seen, _)| seen == key)
            .map(|(_, value)| value)
            .expect("no value under that key")
    }

    pub(crate) fn keys(&self) -> Vec<String> {
        self.storage.keys_in(NAMESPACE)
    }

    pub(crate) fn deleted_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.log.deletes().into_iter().map(|(_, key)| key).collect();
        keys.sort();
        keys
    }

    pub(crate) async fn store(&self) -> Arc<PoolStore> {
        let store = Arc::new(PoolStore::new(self.cell.clone()));
        let skipped = store.load().await.unwrap();
        assert!(skipped.is_empty(), "unreadable accounts: {skipped:?}");
        store
    }
}

pub(crate) fn pool_with(adapters: Vec<Arc<dyn VendorAdapter>>) -> DynaModelPoolPlugin {
    let store = Arc::new(PoolStore::new(ContextCell::new()));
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

pub(crate) fn new_account(id: &str, vendor: Vendor, identity: &str, expires_at: i64) -> NewAccount {
    NewAccount {
        id: id.to_owned(),
        vendor,
        label: format!("{id}-label"),
        identity: identity.to_owned(),
        grant: TokenGrant {
            access_token: SecretString::new(format!("access-{id}-v1")),
            refresh_token: SecretString::new(format!("refresh-{id}-v1")),
            expires_at,
        },
        vendor_meta_json: "{}".to_owned(),
    }
}

pub(crate) async fn stage_and_activate(
    store: &PoolStore,
    id: &str,
    vendor: Vendor,
    identity: &str,
    expires_at: i64,
) {
    store
        .stage_account(new_account(id, vendor, identity, expires_at), 1_000)
        .await
        .unwrap();
    store.activate_account(id, 1_001).await.unwrap();
}

pub(crate) async fn pool_with_account(
    host: &TestHost,
    vendor: Vendor,
    adapters: Vec<Arc<dyn VendorAdapter>>,
) -> Arc<DynaModelPoolPlugin> {
    let plugin = host.plugin(adapters).await;
    stage_and_activate(
        plugin.store(),
        &format!("acc-{vendor:?}"),
        vendor,
        "pool@example.com",
        9_000_000_000,
    )
    .await;
    plugin
}

pub(crate) fn complete_req(provider: &str, model: &str, session_id: &str) -> CompleteReq {
    CompleteReq {
        config: ModelConfig {
            provider: provider.to_owned(),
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
        headers: Default::default(),
    }
}

pub(crate) fn stream_updates(log: &KernelLog) -> Vec<Value> {
    log.events_on(topics::UI_UPDATED)
        .into_iter()
        .filter(|event| event["kind"] == "stream")
        .collect()
}

pub(crate) fn stream_puts(log: &KernelLog) -> Vec<(String, String, Value)> {
    log.puts_in(STREAM_NS)
}

pub(crate) fn cards(
    accounts: &[crate::quota_status::AccountQuota],
) -> Vec<crate::home_card::CardAccount> {
    accounts
        .iter()
        .map(crate::home_card::CardAccount::from)
        .collect()
}

pub(crate) async fn ui_act(
    plugin: &DynaModelPoolPlugin,
    action_id: &str,
    payload: Value,
) -> nacho_contracts::ui::UiActionRes {
    let req = serde_json::json!({
        "surface_id": "dyna.model-pool.accounts",
        "plugin_id": crate::PLUGIN_ID,
        "service": crate::SERVICE_NAME,
        "action_id": action_id,
        "payload": payload,
    });
    plugin
        .invoke_service(
            crate::SERVICE_NAME,
            "ui_action",
            Payload::json(&req).unwrap(),
        )
        .await
        .unwrap()
        .parse_json()
        .unwrap()
}

pub(crate) async fn ui_render(plugin: &DynaModelPoolPlugin, slot: &str) -> String {
    let out = plugin
        .invoke_service(
            crate::SERVICE_NAME,
            "render_ui",
            Payload::json(&serde_json::json!({ "slot": slot })).unwrap(),
        )
        .await
        .unwrap();
    String::from_utf8(out.body.to_vec()).unwrap()
}
