#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes,
};
use serde_json::{Value, json};

use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::{RESP_SERVICE, ROOMS_SERVICE, SHELL_LOCAL_SERVICE, SUBS_SERVICE};

mod plugin;
mod quickjs;
mod schema;

#[derive(Debug, Clone)]
pub(crate) struct RecordedCall {
    pub service: String,
    pub method: String,
    pub input: Value,
}

#[derive(Default)]
struct StoredKv {
    value: Value,
    version: u64,
}

type WorkerHook = Arc<dyn Fn(&str, &str) + Send + Sync>;

pub(crate) struct MockHost {
    kv: Mutex<BTreeMap<(String, String), StoredKv>>,
    calls: Mutex<Vec<RecordedCall>>,
    sessions: Mutex<BTreeMap<String, Value>>,
    sub_state: Mutex<BTreeMap<(String, String), Value>>,
    next_seq: AtomicU64,
    now_ms: AtomicI64,
    worker_hook: Mutex<Option<WorkerHook>>,
    shell_output: Mutex<Value>,
}

impl MockHost {
    pub(crate) fn new() -> Arc<Self> {
        let host = Arc::new(Self {
            kv: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
            sessions: Mutex::new(BTreeMap::new()),
            sub_state: Mutex::new(BTreeMap::new()),
            next_seq: AtomicU64::new(1),
            now_ms: AtomicI64::new(1_700_000_000_000),
            worker_hook: Mutex::new(None),
            shell_output: Mutex::new(json!({ "exit_code": 0, "stdout": "ok\n", "stderr": "" })),
        });
        host.add_session("ses_root", "root", None, false);
        host
    }

    pub(crate) fn add_session(
        &self,
        id: &str,
        name: &str,
        parent: Option<&str>,
        parent_only_messaging: bool,
    ) {
        self.sessions
            .lock()
            .unwrap()
            .insert(
                id.to_owned(),
                json!({
                    "session": {
                        "id": id,
                        "name": name,
                        "parent": parent,
                        "state": "open",
                        "parent_only_messaging": parent_only_messaging
                    },
                    "depth": usize::from(parent.is_some()),
                    "busy": false
                }),
            );
    }

    pub(crate) fn set_worker_hook<F>(&self, hook: F)
    where
        F: Fn(&str, &str) + Send + Sync + 'static,
    {
        *self.worker_hook.lock().unwrap() = Some(Arc::new(hook));
    }

    pub(crate) fn calls_to(&self, service: &str, method: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.service == service && c.method == method)
            .map(|c| c.input.clone())
            .collect()
    }

    fn handle_storage(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "kv_get" => self.kv_get(decode(input)?),
            "kv_list" => self.kv_list(decode(input)?),
            "kv_batch" => self.kv_batch(decode(input)?),
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    fn kv_get(&self, req: KvGetReq) -> Result<Value, HostError> {
        let guard = self.kv.lock().unwrap();
        let res = match guard.get(&(req.namespace, req.key)) {
            Some(entry) => KvGetRes {
                value: Some(entry.value.clone()),
                version: entry.version,
            },
            None => KvGetRes {
                value: None,
                version: 0,
            },
        };
        encode(&res)
    }

    fn kv_list(&self, req: KvListReq) -> Result<Value, HostError> {
        let guard = self.kv.lock().unwrap();
        let entries = guard
            .iter()
            .filter(|((ns, k), _)| ns == &req.namespace && k.starts_with(&req.prefix))
            .map(|((_, k), e)| KvEntry {
                key: k.clone(),
                value: e.value.clone(),
            })
            .collect();
        encode(&KvListRes { entries })
    }

    fn kv_batch(&self, req: KvBatchReq) -> Result<Value, HostError> {
        let mut guard = self.kv.lock().unwrap();
        for op in &req.ops {
            let (ns, key, expected) = match op {
                KvBatchOp::Put {
                    namespace,
                    key,
                    expected_version,
                    ..
                }
                | KvBatchOp::Delete {
                    namespace,
                    key,
                    expected_version,
                } => (namespace, key, *expected_version),
            };
            if let Some(exp) = expected {
                let current = guard.get(&(ns.clone(), key.clone())).map_or(0, |e| e.version);
                if current != exp {
                    return encode(&KvBatchRes {
                        applied: false,
                        versions: Vec::new(),
                        conflicts: Vec::new(),
                    });
                }
            }
        }
        let mut versions = Vec::with_capacity(req.ops.len());
        for op in req.ops {
            match op {
                KvBatchOp::Put {
                    namespace,
                    key,
                    value,
                    ..
                } => {
                    let next_ver = guard
                        .get(&(namespace.clone(), key.clone()))
                        .map_or(0, |e| e.version)
                        + 1;
                    guard.insert(
                        (namespace, key),
                        StoredKv {
                            value,
                            version: next_ver,
                        },
                    );
                    versions.push(next_ver);
                }
                KvBatchOp::Delete { namespace, key, .. } => {
                    guard.remove(&(namespace, key));
                    versions.push(0);
                }
            }
        }
        encode(&KvBatchRes {
            applied: true,
            versions,
            conflicts: Vec::new(),
        })
    }

    fn handle_rooms(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "list_sessions" => {
                let sessions: Vec<Value> = self.sessions.lock().unwrap().values().cloned().collect();
                Ok(json!({ "room_id": input["room_id"], "sessions": sessions }))
            }
            "start_session" => {
                let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
                let id = format!("ses_{seq}");
                let name = input["name"].as_str().unwrap_or("s").to_owned();
                let parent = input["parent"].as_str().map(str::to_owned);
                let parent_only = input["parent_only_messaging"].as_bool().unwrap_or(false);
                self.add_session(&id, &name, parent.as_deref(), parent_only);
                if input["isolated_context"].as_bool() == Some(true)
                    && let Some(hook) = self.worker_hook.lock().unwrap().clone()
                {
                    let brief = input["brief"].as_str().unwrap_or_default().to_owned();
                    let id_clone = id.clone();
                    tokio::spawn(async move {
                        hook(&id_clone, &brief);
                    });
                }
                Ok(json!({
                    "session": {
                        "id": id,
                        "name": name,
                        "parent": parent,
                        "state": "open",
                        "parent_only_messaging": parent_only
                    },
                    "depth": 1
                }))
            }
            "close_session" => {
                if let Some(sid) = input["session_id"].as_str()
                    && let Some(entry) = self.sessions.lock().unwrap().get_mut(sid)
                {
                    entry["session"]["state"] = Value::String("closed".to_owned());
                }
                Ok(json!({ "closed": [input["session_id"]], "dropped_deliveries": 0 }))
            }
            "steer_session" => Ok(json!({ "session_id": input["session_id"], "queued": true })),
            "set_session_paused" => Ok(json!({
                "session_id": input["session_id"],
                "paused": input["paused"],
                "resumed": false
            })),
            "post_notice" => Ok(json!({ "event_id": "evt_1", "seq": 1, "delivered_to": [] })),
            _ => Err(HostError::new("unknown_method", method)),
        }
    }

    fn handle_subs(&self, method: &str, input: Value) -> Result<Value, HostError> {
        if method != "state" {
            return Err(HostError::new("unknown_method", method));
        }
        let id = input["id"].as_str().unwrap_or_default().to_owned();
        let key = input["key"].as_str().unwrap_or_default().to_owned();
        let mut guard = self.sub_state.lock().unwrap();
        if let Some(val) = input.get("value") {
            guard.insert((id, key.clone()), val.clone());
            Ok(json!({ "key": key, "value": val }))
        } else {
            let found = guard.get(&(id, key.clone())).cloned().unwrap_or(Value::Null);
            Ok(json!({ "key": key, "value": found }))
        }
    }
}

impl Host for MockHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(RecordedCall {
                service: service.to_owned(),
                method: method.to_owned(),
                input: input.clone(),
            });
            match service {
                services::STORAGE => self.handle_storage(method, input),
                ROOMS_SERVICE => self.handle_rooms(method, input),
                RESP_SERVICE => Ok(json!({ "ok": true })),
                SUBS_SERVICE => self.handle_subs(method, input),
                services::RUNTIMES => Err(HostError::new("service_not_found", "no runtimes")),
                SHELL_LOCAL_SERVICE => Ok(self.shell_output.lock().unwrap().clone()),
                _ => Ok(json!({})),
            }
        })
    }

    fn now_ms(&self) -> i64 {
        self.now_ms.load(Ordering::Relaxed)
    }
}
