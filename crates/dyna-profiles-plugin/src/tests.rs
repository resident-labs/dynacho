use std::collections::BTreeMap;
use std::sync::Mutex;

use dyna_accounts_contracts::{AccountProvider, LIST_ACCOUNT_PROVIDERS, ListAccountProvidersRes};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{ID, LINK_SERVICE, OPS_SERVICE, POOL_SERVICE, ROOMS_SERVICE, SERVICE};

mod account_providers;
mod calls;
mod edits;
mod settings;
mod settings_actions;
mod tools_and_prompt;

struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    sessions: Mutex<BTreeMap<String, Value>>,
    calls: Mutex<Vec<(String, String, Value)>>,
    account_providers: Mutex<Option<Vec<AccountProvider>>>,
    provider_ready: bool,
    op_state: &'static str,
}

impl FakeHost {
    fn new() -> Self {
        Self {
            kv: Mutex::new(BTreeMap::new()),
            sessions: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
            account_providers: Mutex::new(None),
            provider_ready: true,
            op_state: "done",
        }
    }

    fn set_account_providers(&self, providers: Vec<AccountProvider>) {
        *self.account_providers.lock().unwrap() = Some(providers);
    }

    fn add_session(&self, id: &str, room_id: &str, profile: &str) {
        self.sessions.lock().unwrap().insert(
            id.to_owned(),
            json!({ "id": id, "room_id": room_id, "name": id, "profile": profile, "state": "open" }),
        );
    }

    fn set_session_state(&self, id: &str, state: &str) {
        self.sessions
            .lock()
            .unwrap()
            .get_mut(id)
            .expect("a seeded session")["state"] = json!(state);
    }

    fn sessions_in(&self, room_id: &str) -> Vec<Value> {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .filter(|s| s["room_id"] == room_id)
            .map(|s| json!({ "session": s, "depth": 1, "busy": false }))
            .collect()
    }

    fn calls_to(&self, service: &str, method: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, m, _)| s == service && m == method)
            .map(|(_, _, input)| input.clone())
            .collect()
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, _) => self.storage(method, input),
            (ROOMS_SERVICE, "get_session") => self.get_session(&input),
            (ROOMS_SERVICE, "list_sessions") => Ok(json!({
                "room_id": input["room_id"],
                "sessions": self.sessions_in(input["room_id"].as_str().unwrap_or_default()),
            })),
            (ROOMS_SERVICE, "get_session_room") => Ok(json!({
                "room_id": self.get_session(&input).ok().and_then(|s| s.get("room_id").cloned())
            })),
            (services::MODEL_CATALOG, "lookup") => Ok(json!({
                "capabilities": { "vision": true, "context_window": 200_000 }
            })),
            (services::PROVIDERS, "resolve_model") => Ok(self.resolve_model(&input)),
            (POOL_SERVICE, LIST_ACCOUNT_PROVIDERS) => self.list_account_providers(),
            (POOL_SERVICE, "complete") => Ok(completion("from pool")),
            (services::LLM, "complete") => llm_complete(&input),
            (OPS_SERVICE, "op_submit") => Ok(self.op_submit()),
            (services::PROVIDERS, "get_state") => Ok(provider_state()),
            (ROOMS_SERVICE, "list_rooms") => Ok(json!({ "rooms": [
                { "id": "room_1", "name": "dyna", "paused": false },
                { "id": "room_2", "name": "web", "paused": true },
            ] })),
            (services::TOOLS, _) | (LINK_SERVICE, "allow") | (SHELL, _) => Ok(Value::Null),
            _ => Err(HostError::new(
                "service_not_found",
                format!("{service}.{method}"),
            )),
        }
    }

    fn storage(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let mut kv = self.kv.lock().unwrap();
        match method {
            "kv_get" => {
                let req: KvGetReq = decode(input)?;
                encode(&KvGetRes {
                    value: kv.get(&(req.namespace, req.key)).cloned(),
                })
            }
            "kv_put" => {
                let req: KvPutReq = decode(input)?;
                kv.insert((req.namespace, req.key), req.value);
                Ok(Value::Null)
            }
            "kv_delete" => {
                let req: KvDeleteReq = decode(input)?;
                kv.remove(&(req.namespace, req.key));
                Ok(Value::Null)
            }
            "kv_list" => {
                let req: KvListReq = decode(input)?;
                let entries = kv
                    .iter()
                    .filter(|((ns, key), _)| *ns == req.namespace && key.starts_with(&req.prefix))
                    .map(|((_, key), value)| KvEntry {
                        key: key.clone(),
                        value: value.clone(),
                    })
                    .collect();
                encode(&KvListRes { entries })
            }
            other => Err(HostError::new("unknown_method", other)),
        }
    }

    fn get_session(&self, input: &Value) -> Result<Value, HostError> {
        let id = input["session_id"].as_str().unwrap_or_default();
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| HostError::new("session_not_found", id))
    }

    fn resolve_model(&self, input: &Value) -> Value {
        json!({
            "config": {
                "provider": "anthropic",
                "model": input["model"],
                "base_url": "https://api.example.test/v1",
                "api_key": "fake-key-for-tests",
                "reasoning_effort": input["reasoning_effort"],
            },
            "provider_label": "Anthropic",
            "supports_vision": false,
            "context_window": 64_000,
            "ready": self.provider_ready,
        })
    }

    fn op_submit(&self) -> Value {
        json!({
            "operation": {
                "id": "op_1",
                "state": self.op_state,
                "result": { "ok": true, "summary": "ok", "output": { "applied": true } }
            }
        })
    }

    fn list_account_providers(&self) -> Result<Value, HostError> {
        let Some(providers) = self.account_providers.lock().unwrap().clone() else {
            return Err(HostError::new(
                "service_not_found",
                format!("{POOL_SERVICE}.{LIST_ACCOUNT_PROVIDERS}"),
            ));
        };
        encode(&ListAccountProvidersRes { providers })
    }
}

fn llm_complete(input: &Value) -> Result<Value, HostError> {
    if input["config"]["model"] == "leaky-model" {
        let key = input["config"]["api_key"].as_str().unwrap_or_default();
        return Err(HostError::new(
            "transport",
            format!(
                "error sending request for url (https://api.example.test/v1/models/leaky-model?key={key})"
            ),
        ));
    }
    Ok(completion("from llm"))
}

const SHELL: &str = "service.ui.shell";

fn preset(id: &str, label: &str, key_source: &str) -> Value {
    json!({
        "id": id,
        "label": label,
        "protocol": "openai",
        "default_base_url": "https://api.example.test/v1",
        "models": ["some/model", "other/model"],
        "key_source": key_source,
    })
}

fn provider_state() -> Value {
    json!({
        "providers": [
            preset("openrouter", "OpenRouter", "stored"),
            preset("groq", "Groq", "missing"),
        ],
        "active_provider_id": "",
        "active_model": "",
        "ready": true,
    })
}

fn completion(content: &str) -> Value {
    json!({ "content": content, "tool_calls": [], "finish_reason": "stop" })
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.calls
            .lock()
            .unwrap()
            .push((service.to_owned(), method.to_owned(), input.clone()));
        let result = self.handle(service, method, input);
        Box::pin(async move { result })
    }
}

fn call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    block_on(api::dispatch(host, method, input))
}

fn profile(name: &str, provider: &str, route: &str, model: &str) -> Value {
    json!({
        "name": name,
        "provider": provider,
        "route": route,
        "model": model,
        "thinking": "high",
        "description": "for tests",
        "ratings": { "taste": 8, "diagnostics": 7, "intelligence": 9, "cost": 3 },
        "max_concurrent": 2
    })
}

fn edit(host: &FakeHost, args: Value) -> Result<Value, HostError> {
    let req = json!({
        "op_id": "op_test",
        "kind": crate::manifest::EDIT_KIND,
        "room_id": "room_1",
        "actor": { "kind": "session", "session": "ses_root" },
        "args": args,
        "requested_by": ID,
    });
    call(host, "execute_approved", req)
}

fn create(host: &FakeHost, value: Value) {
    edit(host, json!({ "action": "create", "profile": value })).unwrap();
}

fn seed(host: &FakeHost) {
    create(
        host,
        profile("opus", "anthropic", "accounts", "claude-opus-4-5"),
    );
    create(
        host,
        profile("router", "openrouter", "api_key", "some/model"),
    );
}

#[test]
fn the_plugin_names_its_service() {
    assert_eq!(ID, "dyna.profiles");
    assert_eq!(SERVICE, "service.dyna_profiles");
}
