#![cfg(feature = "native")]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_session_adapter::SessionAdapterNativePlugin;
use dyna_subscriptions::{DynaSubscriptionsNativePlugin, SERVICE as SERVICE_SUBS};
use nacho_contracts::agent::RunTurnReq;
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
    turns: Mutex<Vec<RunTurnReq>>,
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
            (services::TIMER, _) => Ok(json!({ "ok": true })),
            (services::SESSION, "list_sessions") => {
                let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).clone();
                Ok(json!({ "sessions": sessions }))
            }
            (services::RUNTIMES, "turn_status") => {
                Ok(json!({ "session_id": input["session_id"], "running": false, "step": 0 }))
            }
            (services::RUNTIMES, "run_turn") => {
                let req: RunTurnReq = from_json(input)?;
                self.turns.lock().unwrap_or_else(|e| e.into_inner()).push(req);
                Ok(json!({ "ok": true }))
            }
            (services::PROVIDERS, "resolve_model") => Ok(json!({
                "config": { "provider": "mock", "model": "mock-1" },
                "provider_label": "Mock",
                "supports_vision": false,
                "context_window": 128000,
                "ready": true
            })),
            (services::GITHUB, "list_prs") => Ok(json!({ "pull_requests": [] })),
            (services::GITHUB, "list_issues") => Ok(json!({ "issues": [] })),
            ("service.dyna_rooms", "list_rooms") => Ok(json!({ "rooms": [] })),
            ("service.dyna_rooms", "list_repos") => Ok(json!({ "repos": [] })),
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
                services::TIMER.to_owned(),
                services::SESSION.to_owned(),
                services::RUNTIMES.to_owned(),
                services::PROVIDERS.to_owned(),
                services::GITHUB.to_owned(),
                "service.dyna_rooms".to_owned(),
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
                services::TIMER,
                services::SESSION,
                services::RUNTIMES,
                services::PROVIDERS,
                services::GITHUB,
                "service.dyna_rooms",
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
        .register_plugin(Arc::new(SessionAdapterNativePlugin::new()), Payload::empty())
        .await?;
    kernel
        .register_plugin(
            Arc::new(DynaSubscriptionsNativePlugin::new()),
            Payload::empty(),
        )
        .await?;
    Ok(kernel)
}

async fn subs_call(kernel: &Kernel, method: &str, body: Value) -> Result<Value, KernelError> {
    kernel
        .call_service(SERVICE_SUBS, method, Payload::json(&body)?)
        .await?
        .parse_json()
}

#[tokio::test]
async fn subscriptions_runs_standalone_on_stock_nacho_without_rooms() -> Result<(), KernelError> {
    let stock = Arc::new(StockNachoMock::default());
    *stock.sessions.lock().unwrap_or_else(|e| e.into_inner()) = vec![
        json!({ "id": "t_root", "title": "Main", "kind": "thread" }),
        json!({ "id": "t_child", "title": "Child", "parent_session_id": "t_root", "kind": "subagent" }),
    ];
    let kernel = mount_standalone_kernel(Arc::clone(&stock)).await?;

    let added = subs_call(
        &kernel,
        "add",
        json!({
            "scope": "session",
            "room_id": "default",
            "session_id": "t_child",
            "actor_session": "t_root",
            "on": ["service.message"],
            "where": ["service=alerts"],
            "wake": "t_child"
        }),
    )
    .await?;
    assert_eq!(added["subscription"]["wake"], "t_child");

    let hit = subs_call(
        &kernel,
        "ingest_feed",
        json!({
            "room_id": "default",
            "service": "alerts",
            "msg_id": "m1",
            "author": "mon",
            "text": "disk full"
        }),
    )
    .await?;
    assert_eq!(hit["fired"], 1);

    for _ in 0..40 {
        if !stock.turns.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let turns = stock.turns.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].session_id, "t_child");
    assert!(turns[0].prompt.contains("disk full"));
    Ok(())
}
