#![allow(dead_code)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use dyna_goals::SERVICE as SERVICE_GOALS;
use dyna_ops::SERVICE as SERVICE_OPS;
use dyna_subscriptions::SERVICE as SERVICE_SUBS;
use nacho_contracts::exec::CodeModeRunRes;
use nacho_contracts::llm::{CompleteReq, CompleteRes, ModelConfig, ToolCall, ToolDef};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes,
    KvListReq, KvListRes, KvPutReq, LogAppendReq, LogAppendRes, LogEntry, LogReadReq, LogReadRes,
};
use nacho_durable_loop::DurableLoopNativePlugin;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, Kernel, KernelError, Manifest, Payload, PluginInstance,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use session_log::SessionLogNativePlugin;
use tokio::sync::Notify;

pub const SERVICE_ROOMS: &str = "service.dyna_rooms";
pub const SERVICE_PROFILES: &str = "service.dyna_profiles";

#[derive(Default)]
pub struct MemoryStoragePlugin {
    pub kv: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    pub logs: Mutex<BTreeMap<String, Vec<LogEntry>>>,
    pub fail_log_read: AtomicBool,
    pub log_reads: AtomicUsize,
}

impl MemoryStoragePlugin {
    pub fn handle(&self, method: &str, input: Payload) -> Result<Payload, KernelError> {
        match method {
            "kv_get" => self.kv_get(input),
            "kv_put" => self.kv_put(input),
            "kv_delete" => self.kv_delete(input),
            "kv_list" => self.kv_list(input),
            "log_append" => self.log_append(input),
            "log_read" => self.log_read(input),
            other => Err(KernelError::plugin("unknown_method", other)),
        }
    }

    pub fn kv_get(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: KvGetReq = input.parse_json()?;
        let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let value = guard.get(&(req.namespace, req.key)).map(|(v, _)| v.clone());
        Payload::json(&KvGetRes { value })
    }

    pub fn kv_put(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: KvPutReq = input.parse_json()?;
        let mut guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let cur = guard
            .get(&(req.namespace.clone(), req.key.clone()))
            .map_or(0, |(_, v)| *v);
        guard.insert((req.namespace, req.key), (req.value, cur + 1));
        Payload::json(&Value::Null)
    }

    pub fn kv_delete(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: KvDeleteReq = input.parse_json()?;
        self.kv
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(req.namespace, req.key));
        Payload::json(&Value::Null)
    }

    pub fn kv_list(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: KvListReq = input.parse_json()?;
        let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let entries = guard
            .iter()
            .filter(|((ns, k), _)| ns == &req.namespace && k.starts_with(&req.prefix))
            .map(|((_, k), (v, _))| KvEntry {
                key: k.clone(),
                value: v.clone(),
            })
            .collect();
        Payload::json(&KvListRes { entries })
    }

    pub fn log_append(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: LogAppendReq = input.parse_json()?;
        let mut guard = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        let list = guard.entry(req.stream).or_default();
        let cur = list.last().map_or(0, |e| e.seq);
        let seq = cur + 1;
        list.push(LogEntry {
            seq,
            data: req.data,
        });
        Payload::json(&LogAppendRes { seq })
    }

    pub fn log_read(&self, input: Payload) -> Result<Payload, KernelError> {
        self.log_reads.fetch_add(1, Ordering::Relaxed);
        if self.fail_log_read.load(Ordering::Relaxed) {
            return Err(KernelError::plugin("log_read_failed", "test storage unavailable"));
        }
        let req: LogReadReq = input.parse_json()?;
        let guard = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        let mut entries: Vec<LogEntry> = guard
            .get(&req.stream)
            .map(|list| {
                list.iter()
                    .filter(|e| e.seq > req.after_seq)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if let Some(limit) = req.limit {
            entries.truncate(limit);
        }
        Payload::json(&LogReadRes { entries })
    }
}

impl PluginInstance for MemoryStoragePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.storage".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::STORAGE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::STORAGE)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let res = self.handle(method, input);
        Box::pin(async move { res })
    }
}

#[derive(Default)]
pub struct CompletionGate {
    pub entered: Notify,
    pub release: Notify,
}

#[derive(Default)]
pub struct MockLlmPlugin {
    pub responses: Mutex<VecDeque<CompleteRes>>,
    pub next_gate: Mutex<Option<Arc<CompletionGate>>>,
    pub requests: Mutex<Vec<CompleteReq>>,
}

impl MockLlmPlugin {
    pub fn push(&self, content: &str, tool_calls: Vec<ToolCall>) {
        self.responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(CompleteRes {
                content: content.to_owned(),
                tool_calls,
                finish_reason: "stop".to_owned(),
                usage: None,
            });
    }

    pub fn recorded(&self) -> Vec<CompleteReq> {
        self.requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl PluginInstance for MockLlmPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.llm".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::LLM.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::LLM)?;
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
            if method != "complete" {
                return Err(KernelError::plugin("unknown_method", method));
            }
            let req: CompleteReq = input.parse_json()?;
            self.requests
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(req);
            let gate = self.next_gate.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(gate) = gate {
                gate.entered.notify_one();
                gate.release.notified().await;
            }
            let res = self
                .responses
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front()
                .ok_or_else(|| KernelError::plugin("no_completion", "no mock completion queued"))?;
            Payload::json(&res)
        })
    }
}

#[derive(Default)]
pub struct MockCodeModePlugin {
    pub entered: Option<Arc<Notify>>,
    pub release: Option<Arc<Notify>>,
    pub runs: Mutex<Vec<String>>,
}

impl PluginInstance for MockCodeModePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.codemode".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::CODEMODE.to_owned(), services::TOOLS.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::CODEMODE)?;
            let _ = ctx.provide_service(services::TOOLS)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let entered = self.entered.clone();
        let release = self.release.clone();
        let runs = &self.runs;
        Box::pin(async move {
            let tool_def = ToolDef {
                name: "code_exec".to_owned(),
                description: "mock code exec".to_owned(),
                parameters: json!({"type": "object"}),
            };
            match method {
                "tool_def" => Payload::json(&tool_def),
                "list_defs" => Payload::json(&nacho_contracts::tools::ListToolsRes {
                    tools: vec![tool_def],
                }),
                "register_tool" | "unregister_plugin" => Payload::json(&Value::Null),
                "run" | "invoke" => {
                    if let Ok(value) = input.parse_json::<Value>() {
                        runs.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(value["session_id"].as_str().unwrap_or_default().to_owned());
                    }
                    if let Some(notify) = entered {
                        notify.notify_one();
                    }
                    if let Some(gate) = release {
                        gate.notified().await;
                    }
                    if method == "invoke" {
                        Payload::json(&nacho_contracts::tools::InvokeToolRes {
                            ok: true,
                            summary: "ok".to_owned(),
                            output: "ok".to_owned(),
                            file_path: None,
                            additions: 0,
                            deletions: 0,
                            backend_used: Some("mock".to_owned()),
                            run_id: None,
                            images: Vec::new(),
                            exit_code: Some(0),
                        })
                    } else {
                        Payload::json(&CodeModeRunRes {
                            stdout: "ok".to_owned(),
                            stderr: String::new(),
                            exit_code: 0,
                            files_modified: Vec::new(),
                            files_deleted: Vec::new(),
                            backend_used: "mock".to_owned(),
                        })
                    }
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

pub fn mock_model_config() -> ModelConfig {
    ModelConfig {
        provider: "mock".to_owned(),
        model: "mock-model".to_owned(),
        base_url: None,
        api_key: None,
        account_id: None,
        max_tokens: None,
        reasoning_effort: None,
    }
}

#[derive(Default)]
pub struct MockProfilesPlugin;

impl PluginInstance for MockProfilesPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.profiles".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![SERVICE_PROFILES.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(SERVICE_PROFILES)?;
            let _ = ctx.intercept("dyna.profiles.lookup", 0)?;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if topic != "dyna.profiles.lookup" {
                return Ok(InterceptOutcome::Pass(data));
            }
            let input: Value = if data.body.is_empty() { Value::Null } else { data.parse_json()? };
            let out = match input["method"].as_str().unwrap_or_default() {
                "resolve" => json!({ "model_config": mock_model_config() }),
                "get" => json!({ "profile": { "name": input["name"] } }),
                other => return Err(KernelError::plugin("unknown_method", other)),
            };
            Ok(InterceptOutcome::Halt(Payload::json(&out)?))
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let input: Value = if input.body.is_empty() { Value::Null } else { input.parse_json()? };
            let out = match method {
                "resolve" => json!({ "model_config": mock_model_config() }),
                "get" => json!({ "profile": { "name": input["name"] } }),
                "list" => json!({ "profiles": [{ "name": "mock" }] }),
                dyna_session_contracts::METHOD_VERIFY_STAGED_TURN => Value::Null,
                "link_complete" if input["payload"]["config"]["model"] == "missing" => {
                    return Err(KernelError::plugin("profile_not_found", "profile 'missing' not found"));
                }
                "link_complete" => json!(CompleteRes {
                    content: format!("host answered {}", input["session_id"].as_str().unwrap_or_default()),
                    tool_calls: Vec::new(),
                    finish_reason: "stop".to_owned(),
                    usage: None,
                }),
                other => return Err(KernelError::plugin("unknown_method", other)),
            };
            Payload::json(&out)
        })
    }
}

#[derive(Default)]
pub struct TestOwnerPlugin {
    pub ctx: Mutex<Option<Context>>,
}

impl PluginInstance for TestOwnerPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "dyna.owner".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![
                "service.test_owner".to_owned(),
                "service.test_owner_goals".to_owned(),
                "service.test_owner_ops".to_owned(),
                "service.test_owner_subs".to_owned(),
            ],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service("service.test_owner")?;
            let _ = ctx.provide_service("service.test_owner_goals")?;
            let _ = ctx.provide_service("service.test_owner_ops")?;
            let _ = ctx.provide_service("service.test_owner_subs")?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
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
            let ctx = self
                .ctx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| KernelError::plugin("not_mounted", "owner proxy not mounted"))?;
            let target = match service {
                "service.test_owner_goals" => SERVICE_GOALS,
                "service.test_owner_ops" => SERVICE_OPS,
                "service.test_owner_subs" => SERVICE_SUBS,
                _ => SERVICE_ROOMS,
            };
            ctx.call_service(target, method, input).await
        })
    }
}

#[derive(Default)]
pub struct MockComputePlugin;

impl PluginInstance for MockComputePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.compute".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::COMPUTE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::COMPUTE)?;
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
            let value: Value = input.parse_json().unwrap_or(Value::Null);
            let sid = value["session_id"].as_str().unwrap_or_default().to_owned();
            match method {
                "ensure" => Payload::json(&json!({
                    "session_id": sid,
                    "provider_id": "mock-compute",
                    "service": "service.compute.mock",
                    "tier": "container",
                    "generation": "gen-1",
                    "capabilities": ["workspace_files", "shell", "code_exec"],
                })),
                "set_session_compute" | "clear" => Payload::json(&Value::Null),
                "status" => Payload::json(&json!({
                    "session_id": sid,
                    "runtime_id": "mock-compute",
                    "state": "awake",
                })),
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

#[derive(Default)]
pub struct MockRuntimesPlugin {
    ctx: Mutex<Option<Context>>,
}

impl MockRuntimesPlugin {
    fn ctx(&self) -> Result<Context, KernelError> {
        self.ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "runtimes not mounted"))
    }
}

impl PluginInstance for MockRuntimesPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.runtimes".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::RUNTIMES.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::RUNTIMES)?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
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
            match method {
                "list" => Payload::json(&json!({
                    "default_runtime_id": "local",
                    "runtimes": [{
                        "id": "local",
                        "plugin_id": "nacho.runtime.local",
                        "service": "service.runtime.local",
                        "label": "Local",
                        "icon": "laptop",
                        "description": "test",
                        "readiness": "ready"
                    }],
                })),
                "get_thread_runtime" => {
                    let value: Value = input.parse_json().unwrap_or(Value::Null);
                    let sid = value["session_id"].as_str().unwrap_or_default().to_owned();
                    let req = KvGetReq { namespace: "test_runtimes".to_owned(), key: sid.clone() };
                    let res = self.ctx()?.call_service(services::STORAGE, "kv_get", Payload::json(&req)?).await?;
                    let assigned = res.parse_json::<KvGetRes>()?.value.and_then(|v| v.as_str().map(str::to_owned));
                    let rt = assigned.clone().unwrap_or_else(|| "local".to_owned());
                    Payload::json(&json!({ "session_id": sid, "runtime_id": rt, "assigned_runtime_id": assigned }))
                }
                "set_thread_runtime" => {
                    let value: Value = input.parse_json().unwrap_or(Value::Null);
                    let sid = value["session_id"].as_str().unwrap_or_default().to_owned();
                    let rt = value["runtime_id"].as_str().unwrap_or("local").to_owned();
                    let req = KvPutReq { namespace: "test_runtimes".to_owned(), key: sid, value: Value::String(rt) };
                    let _ = self.ctx()?.call_service(services::STORAGE, "kv_put", Payload::json(&req)?).await?;
                    Payload::json(&Value::Null)
                }
                "unpin_compute" => Payload::json(&Value::Null),
                "run_turn" | "resume" | "steer" | "cancel_turn" | "turn_status" => {
                    self.ctx()?.call_service(services::LOOP, method, input).await
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

pub async fn mount_base_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
) -> Result<Kernel, KernelError> {
    mount_base_kernel_with_profiles(llm, codemode, MockProfilesPlugin).await
}

pub async fn mount_base_kernel_with_profiles(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
    profiles: impl PluginInstance + 'static,
) -> Result<Kernel, KernelError> {
    let kernel = Kernel::new();
    let _ = kernel
        .register_plugin(Arc::new(MemoryStoragePlugin::default()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(SessionLogNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel.register_plugin(llm, Payload::empty()).await?;
    let _ = kernel.register_plugin(codemode, Payload::empty()).await?;
    let _ = kernel
        .register_plugin(Arc::new(MockComputePlugin), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(MockRuntimesPlugin::default()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(DurableLoopNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(TestOwnerPlugin::default()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(profiles), Payload::empty())
        .await?;
    Ok(kernel)
}

pub async fn call_json<Res: DeserializeOwned>(
    kernel: &Kernel,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Res, KernelError> {
    let target = if service == SERVICE_ROOMS {
        "service.test_owner"
    } else {
        service
    };
    let payload = Payload::json(&input)?;
    let out = kernel.call_service(target, method, payload).await?;
    out.parse_json()
}

pub async fn create_room_ids(kernel: &Kernel) -> Result<(String, String), KernelError> {
    let created: Value = call_json(kernel, SERVICE_ROOMS, "create_room", json!({"name": "dyna", "root_profile": "mock"})).await?;
    let room_id = created["room"]["id"]
        .as_str()
        .ok_or_else(|| KernelError::plugin("bad_response", "missing room.id"))?
        .to_owned();
    let root_id = created["root_session"]["id"]
        .as_str()
        .ok_or_else(|| KernelError::plugin("bad_response", "missing root_session.id"))?
        .to_owned();
    Ok((room_id, root_id))
}
