#![cfg(feature = "native")]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use dyna_goals_plugin::{DynaGoalsNativePlugin, SERVICE as SERVICE_GOALS};
use dyna_session_inbox::SessionInboxNativePlugin;
use dyna_session_tree::SessionTreeNativePlugin;
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

fn from_json<T: DeserializeOwned>(value: Value) -> Result<T, KernelError> {
    serde_json::from_value(value).map_err(|err| KernelError::plugin("invalid_json", err.to_string()))
}

fn to_json<T: Serialize>(value: &T) -> Result<Value, KernelError> {
    serde_json::to_value(value).map_err(|err| KernelError::plugin("invalid_json", err.to_string()))
}

#[derive(Default)]
struct StockNachoMock {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    sessions: Mutex<Vec<Value>>,
}

impl StockNachoMock {
    fn handle_storage(&self, method: &str, input: Value) -> Result<Value, KernelError> {
        match method {
            "kv_get" => {
                let req: KvGetReq = from_json(input)?;
                let value = self
                    .kv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&(req.namespace, req.key))
                    .cloned();
                to_json(&KvGetRes { value })
            }
            "kv_put" => {
                let req: KvPutReq = from_json(input)?;
                self.kv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert((req.namespace, req.key), req.value);
                Ok(Value::Null)
            }
            "kv_delete" => {
                let req: KvDeleteReq = from_json(input)?;
                self.kv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&(req.namespace, req.key));
                Ok(Value::Null)
            }
            "kv_list" => {
                let req: KvListReq = from_json(input)?;
                let entries = self
                    .kv
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .filter(|((ns, k), _)| ns == &req.namespace && k.starts_with(&req.prefix))
                    .map(|((_, k), v)| KvEntry {
                        key: k.clone(),
                        value: v.clone(),
                    })
                    .collect();
                to_json(&KvListRes { entries })
            }
            _ => Err(KernelError::ServiceNotFound(format!("storage.{method}"))),
        }
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, KernelError> {
        match (service, method) {
            (services::STORAGE, _) => self.handle_storage(method, input),
            (services::SESSION, "list_sessions") => {
                let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).clone();
                Ok(json!({ "sessions": sessions }))
            }
            (services::RUNTIMES, _) | (services::PROVIDERS, _) => Ok(json!({ "ok": true })),
            _ => Err(KernelError::ServiceNotFound(format!("{service}.{method}"))),
        }
    }
}

impl PluginInstance for StockNachoMock {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "mock.stock-nacho".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![
                services::STORAGE.to_owned(),
                services::SESSION.to_owned(),
                services::RUNTIMES.to_owned(),
                services::PROVIDERS.to_owned(),
            ],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            for svc in [
                services::STORAGE,
                services::SESSION,
                services::RUNTIMES,
                services::PROVIDERS,
            ] {
                let _ = ctx.provide_service(svc)?;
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
        let parsed = if input.body.is_empty() {
            Ok(Value::Null)
        } else {
            input.parse_json()
        };
        let res = parsed.and_then(|value| self.handle(service, method, value));
        Box::pin(async move { Payload::json(&res?) })
    }
}

async fn mount_standalone_kernel(stock: Arc<StockNachoMock>) -> Result<Kernel, KernelError> {
    let kernel = Kernel::new();
    kernel.register_plugin(stock, Payload::empty()).await?;
    kernel
        .register_plugin(Arc::new(SessionInboxNativePlugin::new()), Payload::empty())
        .await?;
    kernel
        .register_plugin(Arc::new(SessionTreeNativePlugin::new()), Payload::empty())
        .await?;
    kernel
        .register_plugin(Arc::new(DynaGoalsNativePlugin::new()), Payload::empty())
        .await?;
    Ok(kernel)
}

async fn goals_call(kernel: &Kernel, method: &str, body: Value) -> Result<Value, KernelError> {
    kernel
        .call_service(SERVICE_GOALS, method, Payload::json(&body)?)
        .await?
        .parse_json()
}

fn default_sessions() -> Vec<Value> {
    vec![
        json!({ "id": "t_root", "title": "Main", "kind": "thread" }),
        json!({ "id": "t_child", "title": "Child", "parent_session_id": "t_root", "kind": "subagent" }),
        json!({ "id": "t_peer", "title": "Peer", "parent_session_id": "t_root", "kind": "subagent" }),
    ]
}

#[tokio::test]
async fn goals_runs_standalone_on_stock_nacho_without_rooms() -> Result<(), KernelError> {
    let stock = Arc::new(StockNachoMock::default());
    *stock.sessions.lock().unwrap_or_else(|e| e.into_inner()) = default_sessions();
    let kernel = mount_standalone_kernel(Arc::clone(&stock)).await?;

    let set = goals_call(
        &kernel,
        "set",
        json!({
            "room_id": "default",
            "actor_session": "t_root",
            "session": "t_child",
            "text": "Ship standalone goals",
            "done_when": "Tests pass"
        }),
    )
    .await?;
    assert_eq!(set["goal"]["id"], "g1");

    let added = goals_call(
        &kernel,
        "item",
        json!({ "room_id": "default", "actor_session": "t_child", "text": "Write test" }),
    )
    .await?;
    assert_eq!(added["item"]["number"], 1);

    let _ = goals_call(
        &kernel,
        "item",
        json!({ "room_id": "default", "actor_session": "t_child", "item": 1, "state": "done" }),
    )
    .await?;
    let journal = goals_call(
        &kernel,
        "journal",
        json!({ "room_id": "default", "actor_session": "t_child", "text": "Passed" }),
    )
    .await?;
    assert_eq!(journal["entries"][0]["text"], "Passed");

    let _ = goals_call(
        &kernel,
        "done",
        json!({ "room_id": "default", "actor_session": "t_child", "summary": "Complete" }),
    )
    .await?;
    let listed = goals_call(&kernel, "list", json!({ "room_id": "default", "all": true })).await?;
    assert_eq!(listed["goals"][0]["state"], "done");
    Ok(())
}

#[tokio::test]
async fn goals_enforces_tree_authority_standalone_without_rooms() -> Result<(), KernelError> {
    let stock = Arc::new(StockNachoMock::default());
    *stock.sessions.lock().unwrap_or_else(|e| e.into_inner()) = default_sessions();
    let kernel = mount_standalone_kernel(Arc::clone(&stock)).await?;

    let root_err = goals_call(
        &kernel,
        "set",
        json!({ "room_id": "default", "session": "t_root", "text": "nope", "done_when": "never" }),
    )
    .await;
    assert!(root_err.is_err());

    let _ = goals_call(
        &kernel,
        "set",
        json!({
            "room_id": "default",
            "actor_session": "t_root",
            "session": "t_child",
            "text": "Scoped goal",
            "done_when": "Done"
        }),
    )
    .await?;

    let peer_err = goals_call(
        &kernel,
        "item",
        json!({ "room_id": "default", "actor_session": "t_peer", "goal": "g1", "text": "hijack" }),
    )
    .await;
    assert!(peer_err.is_err());
    Ok(())
}
