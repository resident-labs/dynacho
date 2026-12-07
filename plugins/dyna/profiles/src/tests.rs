use std::collections::BTreeMap;
use std::sync::Mutex;

use dyna_accounts_contracts::{
    AccountProvider, AuthKind, LIST_ACCOUNT_PROVIDERS, LIST_MODELS, ListAccountProvidersRes,
    ListModelsReq, ListModelsRes, ModelOption, ProviderCapability,
};
use dyna_session_contracts::{
    GetNodeReq, ListNodesReq, ListNodesRes, METHOD_GET_NODE, METHOD_LIST_NODES, SESSION_TREE,
    SessionTreeNode, TOPIC_CODEMODE_ADMISSION, TOPIC_TOOL_DECLARATIONS,
};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{ACCOUNTS_SERVICE, ID, SERVICE, TOPIC_APPROVAL_CHECK};

pub(super) const TEST_POOL_SERVICE: &str = "service.test_model_pool";

mod account_providers;
mod calls;
mod edits;
mod rollout;
mod settings;
mod settings_actions;
mod staged_turn;
mod tools_and_prompt;

struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    sessions: Mutex<BTreeMap<String, (SessionTreeNode, bool)>>,
    calls: Mutex<Vec<(String, String, Value)>>,
    emits: Mutex<Vec<(String, Value)>>,
    account_providers: Mutex<Option<Vec<AccountProvider>>>,
    models: Mutex<BTreeMap<String, Vec<ModelOption>>>,
    catalog_window: Option<u32>,
    storage_failure: Option<&'static str>,
    op_state: &'static str,
    codemode_tool: Option<&'static str>,
    codemode_admission_session: Option<&'static str>,
    tool_declarations_override: Mutex<Option<Value>>,
    completion_tool_calls: Mutex<Vec<Value>>,
}

impl FakeHost {
    fn new() -> Self {
        let default_providers = [
            ("anthropic", "Claude", "sparkles", AuthKind::SignIn),
            ("openai", "ChatGPT", "message-circle", AuthKind::SignIn),
            ("opencode-go", "OpenCode Go", "sparkles", AuthKind::ApiKey),
        ]
        .into_iter()
        .map(|(id, name, icon, auth_kind)| AccountProvider {
            id: id.to_owned(),
            name: name.to_owned(),
            icon: icon.to_owned(),
            service: TEST_POOL_SERVICE.to_owned(),
            runtime_id: None,
            auth_kind,
            capabilities: vec![ProviderCapability::Usage, ProviderCapability::Preferred],
        })
        .collect();
        Self {
            kv: Mutex::new(BTreeMap::new()),
            sessions: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
            emits: Mutex::new(Vec::new()),
            account_providers: Mutex::new(Some(default_providers)),
            models: Mutex::new(BTreeMap::new()),
            catalog_window: Some(200_000),
            storage_failure: None,
            op_state: "done",
            codemode_tool: None,
            codemode_admission_session: None,
            tool_declarations_override: Mutex::new(None),
            completion_tool_calls: Mutex::new(Vec::new()),
        }
    }

    fn set_account_providers(&self, providers: Vec<AccountProvider>) {
        *self.account_providers.lock().unwrap() = Some(providers);
    }

    fn set_models(&self, provider_id: &str, models: Vec<ModelOption>) {
        self.models
            .lock()
            .unwrap()
            .insert(provider_id.to_owned(), models);
    }

    fn add_session(&self, id: &str, room_id: &str, profile: &str) {
        let scope_name = match room_id {
            "room_1" => Some("dyna".to_owned()),
            "room_2" => Some("web".to_owned()),
            _ => None,
        };
        let profile = (!profile.is_empty()).then(|| profile.to_owned());
        self.sessions.lock().unwrap().insert(
            id.to_owned(),
            (
                SessionTreeNode {
                    session_id: id.to_owned(),
                    scope_id: room_id.to_owned(),
                    scope_name,
                    name: Some(id.to_owned()),
                    profile,
                    ..SessionTreeNode::default()
                },
                true,
            ),
        );
    }

    fn set_session_state(&self, id: &str, state: &str) {
        self.sessions
            .lock()
            .unwrap()
            .get_mut(id)
            .expect("a seeded session")
            .1 = state == "open";
    }

    fn list_nodes(&self, input: Value) -> Result<Value, HostError> {
        let req: ListNodesReq = decode(input)?;
        let nodes = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter(|(n, open)| *open && req.scope_id.as_deref().is_none_or(|s| n.scope_id == s))
            .map(|(n, _)| n.clone())
            .collect();
        encode(&ListNodesRes { nodes })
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

    fn emits_to(&self, topic: &str) -> Vec<Value> {
        self.emits
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _)| t == topic)
            .map(|(_, data)| data.clone())
            .collect()
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, _) => self.storage(method, input),
            (SESSION_TREE, METHOD_GET_NODE) => self.get_node(input),
            (SESSION_TREE, METHOD_LIST_NODES) => self.list_nodes(input),
            (services::MODEL_CATALOG, "lookup") => Ok(json!({
                "capabilities": { "vision": true, "context_window": self.catalog_window }
            })),
            (ACCOUNTS_SERVICE, LIST_ACCOUNT_PROVIDERS) => self.list_account_providers(),
            (ACCOUNTS_SERVICE, LIST_MODELS) => self.list_models(input),
            (TEST_POOL_SERVICE, "complete") => Ok(self.completion("from pool")),
            (svc, "complete") if svc.starts_with("service.custom_") => {
                Ok(self.completion(&format!("from {svc}")))
            }
            (services::TOOLS, _) | (SHELL, _) => Ok(Value::Null),
            _ => Err(HostError::new(
                "service_not_found",
                format!("{service}.{method}"),
            )),
        }
    }

    fn storage(&self, method: &str, input: Value) -> Result<Value, HostError> {
        if self.storage_failure == Some(method) {
            return Err(HostError::new("storage_failed", method));
        }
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

    fn get_node(&self, input: Value) -> Result<Value, HostError> {
        let req: GetNodeReq = decode(input)?;
        let (node, _) = self
            .sessions
            .lock()
            .unwrap()
            .get(&req.session_id)
            .cloned()
            .ok_or_else(|| HostError::new("session_not_found", &req.session_id))?;
        encode(&node)
    }

    async fn op_submit(&self, data: Value) -> Value {
        let (state, result) = if self.op_state == "done" {
            let execution = api::dispatch(
                self,
                "execute_approved",
                json!({
                    "op_id": "op_1",
                    "room_id": data["room_id"],
                    "actor": data["actor"],
                    "kind": data["kind"],
                    "args": data["args"],
                    "requested_by": data["plugin_id"],
                }),
            )
            .await;
            match execution {
                Ok(output) => (
                    "done",
                    json!({ "ok": true, "summary": "ok", "output": output }),
                ),
                Err(err) => (
                    "failed",
                    json!({ "ok": false, "summary": err.message, "cause": err.code }),
                ),
            }
        } else {
            (self.op_state, Value::Null)
        };
        json!({ "operation": { "id": "op_1", "state": state, "result": result } })
    }

    fn list_account_providers(&self) -> Result<Value, HostError> {
        let Some(providers) = self.account_providers.lock().unwrap().clone() else {
            return Err(HostError::new(
                "service_not_found",
                format!("{ACCOUNTS_SERVICE}.{LIST_ACCOUNT_PROVIDERS}"),
            ));
        };
        encode(&ListAccountProvidersRes { providers })
    }

    fn list_models(&self, input: Value) -> Result<Value, HostError> {
        let req: ListModelsReq = decode(input)?;
        let Some(models) = self.models.lock().unwrap().get(&req.provider_id).cloned() else {
            return Err(HostError::new(
                "service_not_found",
                format!("{ACCOUNTS_SERVICE}.{LIST_MODELS}"),
            ));
        };
        encode(&ListModelsRes { models })
    }
    fn completion(&self, content: &str) -> Value {
        let tool_calls = self.completion_tool_calls.lock().unwrap().clone();
        json!({ "content": content, "tool_calls": tool_calls, "finish_reason": "stop" })
    }
}

const SHELL: &str = "service.ui.shell";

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

    fn publish<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.emits.lock().unwrap().push((topic.to_owned(), data));
        Box::pin(async move { Ok(()) })
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        self.emits
            .lock()
            .unwrap()
            .push((topic.to_owned(), data.clone()));
        Box::pin(async move {
            if topic == TOPIC_CODEMODE_ADMISSION {
                let mut reply = data;
                if let Some(session) = self.codemode_admission_session {
                    reply["session_id"] = json!(session);
                }
                if let Some(tool) = self.codemode_tool {
                    reply["direct_tool"] = json!(tool);
                }
                return Ok(reply);
            }
            if topic == TOPIC_TOOL_DECLARATIONS {
                if let Some(override_reply) = self.tool_declarations_override.lock().unwrap().clone()
                {
                    return Ok(override_reply);
                }
                let mut reply = data;
                if let Some(tool) = self.codemode_tool
                    && reply["tools"]
                        .as_array()
                        .is_some_and(|tools| tools.iter().any(|t| t["name"] == tool))
                {
                    reply["boxed_tool"] = json!(tool);
                }
                return Ok(reply);
            }
            if topic != TOPIC_APPROVAL_CHECK || self.op_state.is_empty() {
                return Ok(data);
            }
            Ok(self.op_submit(data).await)
        })
    }
}

fn call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    block_on(api::dispatch(host, method, input))
}

fn profile(name: &str, provider: &str, model: &str) -> Value {
    json!({
        "name": name,
        "provider": provider,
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
    create(host, profile("opus", "anthropic", "claude-opus-4-5"));
    create(host, profile("sol", "openai", "gpt-5-codex"));
}

#[test]
fn the_plugin_names_its_service() {
    assert_eq!(ID, "dyna.profiles");
    assert_eq!(SERVICE, "service.dyna_profiles");
}

#[test]
fn a_profile_write_publishes_its_change_for_rooms() {
    let host = FakeHost::new();
    create(&host, profile("haiku", "anthropic", "claude-haiku-4-5"));
    let changed = |host: &FakeHost| {
        host.emits
            .lock()
            .unwrap()
            .iter()
            .filter(|(topic, data)| {
                topic == crate::manifest::TOPIC_PROFILES_CHANGED && data["name"] == "haiku"
            })
            .count()
    };
    assert_eq!(changed(&host), 1, "a create publishes its change");
    let updated =
        json!({ "action": "update", "profile": profile("haiku", "anthropic", "claude-haiku-4-6") });
    edit(&host, updated).unwrap();
    assert_eq!(changed(&host), 2, "an update publishes its change");
    edit(&host, json!({ "action": "remove", "name": "haiku" })).unwrap();
    assert_eq!(changed(&host), 3, "a remove publishes its change");
}
