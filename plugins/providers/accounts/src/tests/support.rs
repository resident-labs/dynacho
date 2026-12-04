use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use dyna_accounts_contracts::{
    self as contracts, AccountProvider, AccountState, AuthKind, PendingSignIn, ProviderCapability,
    RefreshUsageRes, RegisterProviderReq, SignInPendingRes, TOPIC_ACCOUNT_SWITCH, UpsertAccountReq,
};
use nacho_contracts::storage::{KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use nacho_contracts::{services, topics};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::{DynaAccountsPlugin, SERVICE_NAME};

#[derive(Default)]
pub(crate) struct EventLog {
    events: Mutex<Vec<(String, Value)>>,
}

impl EventLog {
    pub(crate) fn events_on(&self, topic: &str) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _)| t == topic)
            .map(|(_, v)| v.clone())
            .collect()
    }
}

pub(crate) struct PutBarrier {
    pub(crate) entered: Arc<Notify>,
    pub(crate) release: Arc<Notify>,
}

struct PutHold {
    prefix: String,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

pub(crate) struct FakeStorage {
    entries: Mutex<HashMap<(String, String), Value>>,
    fail_put_prefix: Mutex<Option<String>>,
    fail_delete_prefix: Mutex<Option<String>>,
    hold_put: Mutex<Option<PutHold>>,
}

impl FakeStorage {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            fail_put_prefix: Mutex::new(None),
            fail_delete_prefix: Mutex::new(None),
            hold_put: Mutex::new(None),
        }
    }

    pub(crate) fn set_fail_put_prefix(&self, prefix: Option<&str>) {
        *self.fail_put_prefix.lock().unwrap() = prefix.map(str::to_owned);
    }

    pub(crate) fn set_fail_delete_prefix(&self, prefix: Option<&str>) {
        *self.fail_delete_prefix.lock().unwrap() = prefix.map(str::to_owned);
    }

    pub(crate) fn hold_next_put(&self, prefix: &str) -> PutBarrier {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        *self.hold_put.lock().unwrap() = Some(PutHold {
            prefix: prefix.to_owned(),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        PutBarrier { entered, release }
    }

    fn take_hold(&self, key: &str) -> Option<(Arc<Notify>, Arc<Notify>)> {
        let mut guard = self.hold_put.lock().unwrap();
        if guard.as_ref().is_some_and(|h| key.starts_with(&h.prefix)) {
            let hold = guard.take()?;
            Some((hold.entered, hold.release))
        } else {
            None
        }
    }

    fn locked(&self) -> MutexGuard<'_, HashMap<(String, String), Value>> {
        self.entries.lock().unwrap()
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
                if let Some(prefix) = self.fail_put_prefix.lock().unwrap().as_deref()
                    && req.key.starts_with(prefix)
                {
                    return Err(KernelError::plugin(
                        "storage_failed",
                        "simulated write failure",
                    ));
                }
                self.locked().insert((req.namespace, req.key), req.value);
                Ok(Payload::empty())
            }
            "kv_delete" => {
                let req: KvDeleteReq = input.parse_json()?;
                if let Some(prefix) = self.fail_delete_prefix.lock().unwrap().as_deref()
                    && req.key.starts_with(prefix)
                {
                    return Err(KernelError::plugin(
                        "storage_failed",
                        "simulated delete failure",
                    ));
                }
                self.locked().remove(&(req.namespace, req.key));
                Ok(Payload::empty())
            }
            "kv_list" => {
                let req: KvListReq = input.parse_json()?;
                let entries = self
                    .locked()
                    .iter()
                    .filter(|((ns, key), _)| *ns == req.namespace && key.starts_with(&req.prefix))
                    .map(|((_, key), value)| KvEntry {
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
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if method == "kv_put"
                && let Ok(req) = input.parse_json::<KvPutReq>()
                && let Some((entered, release)) = self.take_hold(&req.key)
            {
                entered.notify_one();
                release.notified().await;
            }
            self.call(method, input)
        })
    }
}

struct EventRecorder(Arc<EventLog>);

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
            ctx.subscribe(topics::UI_UPDATED)?;
            ctx.subscribe(TOPIC_ACCOUNT_SWITCH)?;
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
            self.0.events.lock().unwrap().push((topic.to_owned(), value));
            Ok(())
        })
    }
}

#[derive(Default)]
pub(crate) struct FakeService {
    pub(crate) id: String,
    pub(crate) service: String,
    pub(crate) calls: Mutex<Vec<(String, Value)>>,
    pub(crate) pending: Mutex<Option<PendingSignIn>>,
    pub(crate) refresh_res: Mutex<RefreshUsageRes>,
    pub(crate) views: Mutex<Vec<Value>>,
}

impl FakeService {
    pub(crate) fn new(id: &str, service: &str) -> Self {
        Self {
            id: id.to_owned(),
            service: service.to_owned(),
            calls: Mutex::new(Vec::new()),
            pending: Mutex::new(None),
            refresh_res: Mutex::new(RefreshUsageRes::default()),
            views: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().unwrap().clone()
    }
}

impl PluginInstance for FakeService {
    fn describe(&self) -> Manifest {
        Manifest {
            id: self.id.clone(),
            version: "0.1.0".to_owned(),
            provides: vec![self.service.clone()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(&self.service)?;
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
            let val: Value = if input.body.is_empty() {
                Value::Null
            } else {
                input.parse_json().unwrap_or(Value::Null)
            };
            self.calls.lock().unwrap().push((method.to_owned(), val));
            match method {
                contracts::SIGNIN_PENDING => {
                    let pending = self.pending.lock().unwrap().clone();
                    Payload::json(&SignInPendingRes { pending })
                }
                contracts::REFRESH_USAGE => {
                    let res = self.refresh_res.lock().unwrap().clone();
                    Payload::json(&res)
                }
                contracts::SIGNIN_FINISH => {
                    Payload::json(&json!({ "account_id": "acc-new" }))
                }
                "list_extensions" => {
                    let views = self.views.lock().unwrap().clone();
                    Payload::json(&json!({ "views": views }))
                }
                "ui_action" => Payload::json(&json!({ "ok": true, "message": null, "data": null })),
                _ => Ok(Payload::empty()),
            }
        })
    }
}

pub(crate) struct TestHost {
    pub(crate) kernel: Kernel,
    pub(crate) events: Arc<EventLog>,
    pub(crate) shell: Arc<FakeService>,
}

impl TestHost {
    pub(crate) async fn new() -> Self {
        Self::with_storage(Arc::new(FakeStorage::new())).await
    }

    pub(crate) async fn with_storage(storage: Arc<FakeStorage>) -> Self {
        let kernel = Kernel::new();
        let events = Arc::new(EventLog::default());
        let shell = Arc::new(FakeService::new("nacho.ui.shell", "service.ui.shell"));
        kernel
            .register_plugin(storage as Arc<dyn PluginInstance>, Payload::empty())
            .await
            .unwrap();
        kernel
            .register_plugin(Arc::new(EventRecorder(Arc::clone(&events))), Payload::empty())
            .await
            .unwrap();
        kernel
            .register_plugin(Arc::clone(&shell) as Arc<dyn PluginInstance>, Payload::empty())
            .await
            .unwrap();
        Self {
            kernel,
            events,
            shell,
        }
    }

    pub(crate) async fn mount_accounts(&self) -> Arc<DynaAccountsPlugin> {
        let plugin = Arc::new(DynaAccountsPlugin::new());
        self.kernel
            .register_plugin(Arc::clone(&plugin) as Arc<dyn PluginInstance>, Payload::empty())
            .await
            .unwrap();
        plugin
    }

    pub(crate) async fn call(&self, method: &str, body: Value) -> Payload {
        self.kernel
            .call_service(SERVICE_NAME, method, Payload::json(&body).unwrap())
            .await
            .unwrap()
    }

    pub(crate) async fn register_provider(&self, plugin_id: &str, provider: AccountProvider) {
        let req = RegisterProviderReq {
            plugin_id: plugin_id.to_owned(),
            provider,
        };
        self.call(contracts::REGISTER_PROVIDER, serde_json::to_value(req).unwrap())
            .await;
    }

    pub(crate) async fn upsert_account(
        &self,
        id: &str,
        provider_id: &str,
        label: &str,
        state: AccountState,
    ) {
        let req = UpsertAccountReq {
            id: id.to_owned(),
            provider_id: provider_id.to_owned(),
            label: label.to_owned(),
            identity: format!("{id}@example.test"),
            state,
            reason: None,
        };
        self.call(contracts::UPSERT_ACCOUNT, serde_json::to_value(req).unwrap())
            .await;
    }

    pub(crate) async fn set_state(&self, id: &str, state: AccountState, reason: Option<&str>) {
        self.call(
            contracts::SET_ACCOUNT_STATE,
            json!({ "account_id": id, "state": state, "reason": reason }),
        )
        .await;
    }
}

pub(crate) fn sample_provider(id: &str, name: &str, service: &str, auth_kind: AuthKind) -> AccountProvider {
    AccountProvider {
        id: id.to_owned(),
        name: name.to_owned(),
        icon: "sparkles".to_owned(),
        service: service.to_owned(),
        runtime_id: None,
        auth_kind,
        capabilities: vec![ProviderCapability::Usage, ProviderCapability::Preferred],
    }
}
