#![forbid(unsafe_code)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_checkins_plugin::{
    CheckinsConfig, DynaCheckinsNativePlugin, SERVICE as SERVICE_CHECKINS, StatusRes,
    TOPIC_TICK as TOPIC_CHECKINS_TICK,
};
use dyna_goals_plugin::{
    DynaGoalsNativePlugin, GoalState, ListGoalsRes, SERVICE as SERVICE_GOALS,
};
use dyna_link_plugin::DynaLinkNativePlugin;
use dyna_ops_plugin::{
    DynaOpsNativePlugin, OpDecideRes, OpListRes, OpState, OpSubmitRes, OpWithdrawRes,
    QuestionAnswerRes, QuestionListRes, SERVICE as SERVICE_OPS,
};
use dyna_responsibilities_plugin::{
    DynaResponsibilitiesNativePlugin, ListRes, SERVICE as SERVICE_RESP, TOPIC_TRANSFER,
    TransferHookPayload,
};
use dyna_rooms_client::{ClientConfig, DynaRoomsClientPlugin};
use dyna_rooms_plugin::{
    DynaRoomsNativePlugin, TOPIC_SESSION_STEP, TOPIC_SESSION_TURN_SETTLED,
};
use dyna_subscriptions_plugin::{
    AddRes as SubAddRes, DynaSubscriptionsNativePlugin, IngestFeedRes, ListRes as SubListRes,
    SERVICE as SERVICE_SUBS, TickRes,
};
use dyna_ui_plugin::DynaUiNativePlugin;
use nacho_contracts::agent::{LoopPhase, RunTurnReq, TurnRes};
use nacho_contracts::exec::CodeModeRunRes;
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::llm::{CompleteReq, CompleteRes, ModelConfig, ToolCall, ToolDef};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvConflict, KvDeleteReq, KvEntry, KvGetReq, KvGetRes,
    KvListReq, KvListRes, KvPutReq, LogAppendReq, LogAppendRes, LogEntry, LogReadReq, LogReadRes,
};
use nacho_contracts::timer::{
    CancelOwnerTimersReq, CancelOwnerTimersRes, CancelTimerReq, CancelTimerRes, ScheduleTimerReq,
    ScheduleTimerRes,
};
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use nacho_contracts::topics;
use nacho_durable_loop::DurableLoopNativePlugin;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, Kernel, KernelError, Manifest, Payload, PluginInstance,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use session_log::SessionLogNativePlugin;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Notify;

const SERVICE_ROOMS: &str = "service.dyna_rooms";
const SERVICE_CLIENT: &str = "service.dyna_rooms_client";

#[derive(Default)]
struct MemoryStoragePlugin {
    kv: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    logs: Mutex<BTreeMap<String, Vec<LogEntry>>>,
}

impl MemoryStoragePlugin {
    fn handle(&self, method: &str, input: Payload) -> Result<Payload, KernelError> {
        match method {
            "kv_get" => self.kv_get(input),
            "kv_put" => self.kv_put(input),
            "kv_delete" => self.kv_delete(input),
            "kv_list" => self.kv_list(input),
            "kv_batch" => self.kv_batch(input),
            "log_append" => self.log_append(input),
            "log_read" => self.log_read(input),
            other => Err(KernelError::plugin("unknown_method", other)),
        }
    }

    fn kv_get(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: KvGetReq = input.parse_json()?;
        let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let (value, version) = match guard.get(&(req.namespace, req.key)) {
            Some((v, ver)) => (Some(v.clone()), *ver),
            None => (None, 0),
        };
        Payload::json(&KvGetRes { value, version })
    }

    fn kv_put(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: KvPutReq = input.parse_json()?;
        let mut guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let cur = guard
            .get(&(req.namespace.clone(), req.key.clone()))
            .map_or(0, |(_, v)| *v);
        guard.insert((req.namespace, req.key), (req.value, cur + 1));
        Payload::json(&Value::Null)
    }

    fn kv_delete(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: KvDeleteReq = input.parse_json()?;
        self.kv
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(req.namespace, req.key));
        Payload::json(&Value::Null)
    }

    fn kv_list(&self, input: Payload) -> Result<Payload, KernelError> {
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

    fn kv_batch(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: KvBatchReq = input.parse_json()?;
        let mut guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = guard.clone();
        let mut versions = Vec::with_capacity(req.ops.len());
        let mut conflicts = Vec::new();
        for op in req.ops {
            apply_batch_op(&mut next, op, &mut versions, &mut conflicts);
        }
        if !conflicts.is_empty() {
            return Payload::json(&KvBatchRes {
                applied: false,
                versions: Vec::new(),
                conflicts,
            });
        }
        *guard = next;
        Payload::json(&KvBatchRes {
            applied: true,
            versions,
            conflicts: Vec::new(),
        })
    }

    fn log_append(&self, input: Payload) -> Result<Payload, KernelError> {
        let req: LogAppendReq = input.parse_json()?;
        let mut guard = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        let list = guard.entry(req.stream).or_default();
        let cur = list.last().map_or(0, |e| e.seq);
        if let Some(exp) = req.expected_seq
            && exp != cur
        {
            return Err(KernelError::plugin("seq_conflict", "expected_seq mismatch"));
        }
        let seq = cur + 1;
        list.push(LogEntry {
            seq,
            data: req.data,
        });
        Payload::json(&LogAppendRes { seq })
    }

    fn log_read(&self, input: Payload) -> Result<Payload, KernelError> {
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

fn apply_batch_op(
    store: &mut BTreeMap<(String, String), (Value, u64)>,
    op: KvBatchOp,
    versions: &mut Vec<u64>,
    conflicts: &mut Vec<KvConflict>,
) {
    let (ns, key, expected, value) = match op {
        KvBatchOp::Put {
            namespace,
            key,
            value,
            expected_version,
        } => (namespace, key, expected_version, Some(value)),
        KvBatchOp::Delete {
            namespace,
            key,
            expected_version,
        } => (namespace, key, expected_version, None),
    };
    let cur = store.get(&(ns.clone(), key.clone())).map_or(0, |(_, v)| *v);
    if let Some(exp) = expected
        && exp != cur
    {
        conflicts.push(KvConflict {
            namespace: ns,
            key,
            expected_version: exp,
            actual_version: cur,
        });
        return;
    }
    match value {
        Some(v) => {
            store.insert((ns, key), (v, cur + 1));
            versions.push(cur + 1);
        }
        None => {
            store.remove(&(ns, key));
            versions.push(0);
        }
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
struct MockLlmPlugin {
    responses: Mutex<VecDeque<CompleteRes>>,
    requests: Mutex<Vec<CompleteReq>>,
}

impl MockLlmPlugin {
    fn push(&self, content: &str, tool_calls: Vec<ToolCall>) {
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

    fn recorded(&self) -> Vec<CompleteReq> {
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
struct MockCodeModePlugin {
    entered: Option<Arc<Notify>>,
    release: Option<Arc<Notify>>,
}

impl PluginInstance for MockCodeModePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.codemode".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::CODEMODE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::CODEMODE)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        _input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let entered = self.entered.clone();
        let release = self.release.clone();
        Box::pin(async move {
            match method {
                "tool_def" => Payload::json(&ToolDef {
                    name: "code_exec".to_owned(),
                    description: "mock code exec".to_owned(),
                    parameters: json!({"type": "object"}),
                }),
                "run" => {
                    if let Some(notify) = entered {
                        notify.notify_one();
                    }
                    if let Some(gate) = release {
                        gate.notified().await;
                    }
                    Payload::json(&CodeModeRunRes {
                        stdout: "ok".to_owned(),
                        stderr: String::new(),
                        exit_code: 0,
                        files_modified: Vec::new(),
                        files_deleted: Vec::new(),
                        backend_used: "mock".to_owned(),
                    })
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

fn mock_model_config() -> ModelConfig {
    ModelConfig {
        provider: "mock".to_owned(),
        model: "mock-model".to_owned(),
        base_url: None,
        api_key: None,
        max_tokens: None,
        reasoning_effort: None,
    }
}

#[derive(Default)]
struct TestOwnerPlugin {
    ctx: Mutex<Option<Context>>,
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

async fn mount_base_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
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
        .register_plugin(Arc::new(DurableLoopNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(TestOwnerPlugin::default()), Payload::empty())
        .await?;
    Ok(kernel)
}

struct LoopbackHttpPlugin;

impl PluginInstance for LoopbackHttpPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.http".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::HTTP.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::HTTP)?;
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
            if method != "request" {
                return Err(KernelError::plugin("unknown_method", method));
            }
            let req: HttpRequest = input.parse_json()?;
            let res = send_loopback_http(req).await?;
            Payload::json(&res)
        })
    }
}

async fn send_loopback_http(req: HttpRequest) -> Result<HttpResponse, KernelError> {
    let rest = req
        .url
        .strip_prefix("http://")
        .ok_or_else(|| KernelError::plugin("bad_url", "expected http:// url"))?;
    let (host_port, path) = match rest.split_once('/') {
        Some((hp, tail)) => (hp, format!("/{tail}")),
        None => (rest, "/".to_owned()),
    };
    let body = req.body.unwrap_or_default();
    let mut head = format!(
        "{} {path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Length: {}\r\nConnection: close\r\n",
        req.method,
        body.len()
    );
    for (k, v) in &req.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let mut stream = TcpStream::connect(host_port)
        .await
        .map_err(|err| KernelError::plugin("http_connect", err.to_string()))?;
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|err| KernelError::plugin("http_write", err.to_string()))?;
    stream
        .write_all(body.as_bytes())
        .await
        .map_err(|err| KernelError::plugin("http_write", err.to_string()))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .await
        .map_err(|err| KernelError::plugin("http_read", err.to_string()))?;
    parse_loopback_response(&raw)
}

fn parse_loopback_response(raw: &[u8]) -> Result<HttpResponse, KernelError> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| KernelError::plugin("http_parse", "malformed response"))?;
    let head = std::str::from_utf8(&raw[..split])
        .map_err(|err| KernelError::plugin("http_parse", err.to_string()))?;
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| KernelError::plugin("http_parse", "missing status"))?;
    let body = String::from_utf8_lossy(&raw[split + 4..]).into_owned();
    Ok(HttpResponse {
        status,
        headers: BTreeMap::new(),
        body,
    })
}

async fn mount_rooms_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
) -> Result<(Kernel, Arc<DynaRoomsNativePlugin>), KernelError> {
    let kernel = mount_base_kernel(llm, codemode).await?;
    let rooms = Arc::new(DynaRoomsNativePlugin::new());
    let cfg = Payload::json(&json!({ "model_config": mock_model_config() }))?;
    let _ = kernel
        .register_plugin(rooms.clone() as Arc<dyn PluginInstance>, cfg)
        .await?;
    Ok((kernel, rooms))
}

async fn mount_rooms_with_link_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
    link_first: bool,
) -> Result<(Kernel, Arc<DynaRoomsNativePlugin>, Arc<DynaLinkNativePlugin>), KernelError> {
    let kernel = mount_base_kernel(llm, codemode).await?;
    let link = Arc::new(DynaLinkNativePlugin::new());
    let rooms = Arc::new(DynaRoomsNativePlugin::new());
    let link_cfg = Payload::json(&json!({ "bind_addr": "127.0.0.1:0" }))?;
    let rooms_cfg = Payload::json(&json!({ "model_config": mock_model_config() }))?;
    if link_first {
        let _ = kernel
            .register_plugin(link.clone() as Arc<dyn PluginInstance>, link_cfg)
            .await?;
        let _ = kernel
            .register_plugin(rooms.clone() as Arc<dyn PluginInstance>, rooms_cfg)
            .await?;
    } else {
        let _ = kernel
            .register_plugin(rooms.clone() as Arc<dyn PluginInstance>, rooms_cfg)
            .await?;
        let _ = kernel
            .register_plugin(link.clone() as Arc<dyn PluginInstance>, link_cfg)
            .await?;
    }
    Ok((kernel, rooms, link))
}

#[derive(Default)]
struct TestSatellitePlugin {
    ctx: Mutex<Option<Context>>,
}

impl PluginInstance for TestSatellitePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "dyna.test_satellite".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec!["service.test_satellite".to_owned()],
            requires: vec![SERVICE_RESP.to_owned()],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service("service.test_satellite")?;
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
            let ctx = self
                .ctx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| KernelError::plugin("not_mounted", "satellite not mounted"))?;
            if method == "checkins_status" {
                ctx.call_service(SERVICE_CHECKINS, "status", input).await
            } else {
                ctx.call_service(SERVICE_RESP, method, input).await
            }
        })
    }
}

async fn mount_rooms_with_resp_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
) -> Result<(Kernel, Arc<DynaRoomsNativePlugin>), KernelError> {
    let kernel = mount_base_kernel(llm, codemode).await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaResponsibilitiesNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(TestSatellitePlugin::default()), Payload::empty())
        .await?;
    let rooms = Arc::new(DynaRoomsNativePlugin::new());
    let cfg = Payload::json(&json!({ "model_config": mock_model_config() }))?;
    let _ = kernel
        .register_plugin(rooms.clone() as Arc<dyn PluginInstance>, cfg)
        .await?;
    Ok((kernel, rooms))
}

struct TransferVetoPlugin {
    reason: String,
}

impl PluginInstance for TransferVetoPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.transfer-veto".to_owned(),
            version: "0.1.0".to_owned(),
            provides: Vec::new(),
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.intercept(TOPIC_TRANSFER, 0)?;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        let reason = self.reason.clone();
        Box::pin(async move {
            if topic != TOPIC_TRANSFER {
                return Ok(InterceptOutcome::Pass(data));
            }
            let mut hook: TransferHookPayload = data.parse_json()?;
            hook.veto = true;
            hook.reason = reason;
            Ok(InterceptOutcome::Halt(Payload::json(&hook)?))
        })
    }
}

async fn call_json<Res: DeserializeOwned>(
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

async fn wait_for_feed_text(
    kernel: &Kernel,
    room_id: &str,
    needle: &str,
) -> Result<Vec<Value>, KernelError> {
    for _ in 0..200 {
        let entries: Vec<Value> = call_json(
            kernel,
            SERVICE_ROOMS,
            "read_feed",
            json!({"room_id": room_id}),
        )
        .await?;
        let found = entries.iter().any(|e| {
            e.get("post")
                .and_then(|p| p.get("text"))
                .and_then(Value::as_str)
                .is_some_and(|t| t.contains(needle))
        });
        if found {
            return Ok(entries);
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    Err(KernelError::plugin(
        "timeout",
        format!("timed out waiting for feed text '{needle}'"),
    ))
}

async fn create_room_ids(kernel: &Kernel) -> Result<(String, String), KernelError> {
    let created: Value = call_json(kernel, SERVICE_ROOMS, "create_room", json!({"name": "dyna"})).await?;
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

async fn start_session_id(
    kernel: &Kernel,
    room_id: &str,
    name: &str,
    parent: &str,
    brief: &str,
) -> Result<String, KernelError> {
    let res: Value = call_json(
        kernel,
        SERVICE_ROOMS,
        "owner_start_session",
        json!({"room_id": room_id, "name": name, "parent": parent, "brief": brief}),
    )
    .await?;
    res["session"]["id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| KernelError::plugin("bad_response", "missing session.id"))
}

async fn mount_box_client(
    kernel: &Kernel,
    room_id: &str,
    session_id: &str,
) -> Result<Kernel, KernelError> {
    let minted: Value = call_json(
        kernel,
        SERVICE_ROOMS,
        "mint_bridge_token",
        json!({"room_id": room_id, "session_id": session_id}),
    )
    .await?;
    let token = minted["token"]
        .as_str()
        .ok_or_else(|| KernelError::plugin("bad_response", "missing token"))?
        .to_owned();
    let url = minted["url"]
        .as_str()
        .ok_or_else(|| KernelError::plugin("bad_response", "missing url"))?
        .to_owned();
    let box_kernel = Kernel::new();
    let _ = box_kernel
        .register_plugin(Arc::new(LoopbackHttpPlugin), Payload::empty())
        .await?;
    let cfg = Payload::json(&ClientConfig {
        bridge_url: url,
        token,
        room_id: room_id.to_owned(),
        session_id: session_id.to_owned(),
    })?;
    let _ = box_kernel
        .register_plugin(Arc::new(DynaRoomsClientPlugin::new()), cfg)
        .await?;
    Ok(box_kernel)
}

async fn invoke_box_tool(
    box_kernel: &Kernel,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> Result<InvokeToolRes, KernelError> {
    call_json(
        box_kernel,
        SERVICE_CLIENT,
        "invoke_tool",
        json!(InvokeToolReq {
            session_id: session_id.to_owned(),
            tool_name: tool_name.to_owned(),
            arguments,
        }),
    )
    .await
}

#[tokio::test]
async fn e2e_room_tree_durable_loop_turn_and_parent_reply() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms, _link) =
        mount_rooms_with_link_kernel(Arc::clone(&llm), codemode, true)
            .await
            .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "")
        .await
        .unwrap();
    let _worker_id = start_session_id(&kernel, &room_id, "worker", &lead_id, "")
        .await
        .unwrap();

    llm.push("worker finished task", Vec::new());
    llm.push("lead got worker reply", Vec::new());

    let box_kernel = mount_box_client(&kernel, &room_id, &lead_id).await.unwrap();
    let post_res = invoke_box_tool(
        &box_kernel,
        "ignored",
        "post",
        json!({"text": "run task", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();
    assert!(post_res.ok);

    let feed = wait_for_feed_text(&kernel, &room_id, "worker finished task")
        .await
        .unwrap();
    assert!(feed.iter().any(|e| e["post"]["text"] == "worker finished task"));
    assert!(!llm.recorded().is_empty());
}

#[tokio::test]
async fn e2e_mid_turn_steer_and_pre_model_live_context_diff() {
    let llm = Arc::new(MockLlmPlugin::default());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let codemode = Arc::new(MockCodeModePlugin {
        entered: Some(Arc::clone(&entered)),
        release: Some(Arc::clone(&release)),
    });
    let (kernel, _rooms) = mount_rooms_with_resp_kernel(Arc::clone(&llm), codemode)
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    llm.push(
        "running code",
        vec![ToolCall {
            id: "c1".to_owned(),
            name: "code_exec".to_owned(),
            arguments: r#"{"code":"echo hi"}"#.to_owned(),
        }],
    );
    llm.push("done after steer", Vec::new());

    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "initial task")
        .await
        .unwrap();
    entered.notified().await;
    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_post",
        json!({"room_id": &room_id, "text": "mid-turn steer", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    release.notify_one();

    let _ = wait_for_feed_text(&kernel, &room_id, "done after steer")
        .await
        .unwrap();
    let reqs = llm.recorded();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[1].messages.iter().any(|m| m.role == "user" && m.content == "mid-turn steer"));
    assert!(reqs[1].messages.iter().all(|m| m.role != "system"));

    let _: Value = call_json(
        &kernel,
        "service.test_satellite",
        "hold",
        json!({"session_id": &worker_id, "kind": "shell_job", "id": "job1", "label": "build"}),
    )
    .await
    .unwrap();
    let hook_req = Payload::json(&json!({"session_id": &worker_id, "turn_id": 2, "step": 0})).unwrap();
    let first: Value = kernel.emit(topics::AGENT_PRE_MODEL, hook_req.clone()).await.unwrap().parse_json().unwrap();
    assert!(first["append"][0]["content"].as_str().unwrap().contains("build"));
    let batch = json!({"ops": first["kv_ops"]});
    let applied: KvBatchRes = call_json(&kernel, services::STORAGE, "kv_batch", batch).await.unwrap();
    assert!(applied.applied);
    let second: Value = kernel.emit(topics::AGENT_PRE_MODEL, hook_req).await.unwrap().parse_json().unwrap();
    assert_eq!(second["append"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn e2e_loopback_tcp_bridge_auth_spoof_rejection_and_revocation() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms, _link) = mount_rooms_with_link_kernel(llm, codemode, true)
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "")
        .await
        .unwrap();
    let box_kernel = mount_box_client(&kernel, &room_id, &worker_id).await.unwrap();

    let posted = invoke_box_tool(
        &box_kernel,
        "spoofed_other_session",
        "post",
        json!({"text": "hello over tcp"}),
    )
    .await
    .unwrap();
    assert!(posted.ok);
    let feed: Vec<Value> = call_json(&kernel, SERVICE_ROOMS, "read_feed", json!({"room_id": &room_id}))
        .await
        .unwrap();
    assert_eq!(feed[0]["from"]["session"], worker_id);

    let listed = invoke_box_tool(
        &box_kernel,
        "spoofed_other_session",
        "session",
        json!({"action": "list"}),
    )
    .await
    .unwrap();
    assert!(listed.ok && listed.output.contains("worker"));

    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "revoke_bridge_token",
        json!({"session_id": &worker_id}),
    )
    .await
    .unwrap();
    let rejected = invoke_box_tool(
        &box_kernel,
        &worker_id,
        "post",
        json!({"text": "after revoke"}),
    )
    .await
    .unwrap();
    assert!(!rejected.ok && rejected.summary.contains("401"));
}

#[tokio::test]
async fn e2e_link_mount_order_independence_via_ready_event() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms, _link) = mount_rooms_with_link_kernel(llm, codemode, false)
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "")
        .await
        .unwrap();
    let box_kernel = mount_box_client(&kernel, &room_id, &worker_id).await.unwrap();

    let posted = invoke_box_tool(
        &box_kernel,
        &worker_id,
        "post",
        json!({"text": "mounted rooms before link"}),
    )
    .await
    .unwrap();
    assert!(posted.ok);
    let hook_req = Payload::json(&json!({"session_id": &worker_id, "turn_id": 1, "step": 0})).unwrap();
    let pre: Value = box_kernel
        .emit(topics::AGENT_PRE_MODEL, hook_req)
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(pre["append"][0]["content"].as_str().unwrap().contains("Contacts: you=worker"));
}

#[tokio::test]
async fn e2e_link_subtree_close_revokes_all_descendant_tokens() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms, _link) = mount_rooms_with_link_kernel(llm, codemode, true)
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "")
        .await
        .unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &lead_id, "")
        .await
        .unwrap();
    let lead_box = mount_box_client(&kernel, &room_id, &lead_id).await.unwrap();
    let worker_box = mount_box_client(&kernel, &room_id, &worker_id).await.unwrap();

    assert!(invoke_box_tool(&lead_box, &lead_id, "session", json!({"action": "list"})).await.unwrap().ok);
    assert!(invoke_box_tool(&worker_box, &worker_id, "session", json!({"action": "list"})).await.unwrap().ok);

    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_close_session",
        json!({"room_id": &room_id, "session_id": &lead_id}),
    )
    .await
    .unwrap();

    let lead_after = invoke_box_tool(&lead_box, &lead_id, "post", json!({"text": "stale"}))
        .await
        .unwrap();
    let worker_after = invoke_box_tool(&worker_box, &worker_id, "post", json!({"text": "stale"}))
        .await
        .unwrap();
    assert!(!lead_after.ok && lead_after.summary.contains("401"));
    assert!(!worker_after.ok && worker_after.summary.contains("401"));
}

#[tokio::test]
async fn e2e_standalone_durable_loop_without_dyna_rooms() {
    let llm = Arc::new(MockLlmPlugin::default());
    llm.push("standalone ok", Vec::new());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let kernel = mount_base_kernel(llm, codemode).await.unwrap();

    let res: TurnRes = call_json(
        &kernel,
        services::LOOP,
        "run_turn",
        json!(RunTurnReq {
            session_id: "standalone_sess".to_owned(),
            prompt: "hi".to_owned(),
            images: Vec::new(),
            model_config: mock_model_config(),
            max_steps: 4,
            step_budget: None,
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        res.phase,
        LoopPhase::Completed {
            answer: "standalone ok".to_owned()
        }
    );
}

async fn list_resp_holds(kernel: &Kernel, session_id: &str) -> Result<ListRes, KernelError> {
    call_json(kernel, SERVICE_RESP, "list", json!({"session_id": session_id})).await
}

#[tokio::test]
async fn e2e_responsibilities_child_hold_progress_and_hand_up_on_close() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms) = mount_rooms_with_resp_kernel(Arc::clone(&llm), codemode)
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "")
        .await
        .unwrap();
    llm.push("worker done", Vec::new());
    llm.push("lead noted", Vec::new());
    let worker_id = start_session_id(&kernel, &room_id, "worker", &lead_id, "do work")
        .await
        .unwrap();

    let before = list_resp_holds(&kernel, &lead_id).await.unwrap();
    assert_eq!(before.holds.len(), 1);
    assert_eq!((before.holds[0].kind.as_str(), before.holds[0].id.as_str()), ("child", worker_id.as_str()));
    assert_eq!(before.holds[0].owner_plugin.as_str(), "dyna.rooms");
    let initial_progress = before.holds[0].last_progress_at_ms;

    let _ = wait_for_feed_text(&kernel, &room_id, "worker done").await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let after = list_resp_holds(&kernel, &lead_id).await.unwrap();
    assert!(after.holds[0].last_progress_at_ms >= initial_progress);

    let _: Value = call_json(
        &kernel,
        "service.test_satellite",
        "hold",
        json!({"session_id": &worker_id, "kind": "goal", "id": "g1", "label": "ship"}),
    )
    .await
    .unwrap();
    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_close_session",
        json!({"room_id": &room_id, "session_id": &worker_id}),
    )
    .await
    .unwrap();

    assert!(list_resp_holds(&kernel, &worker_id).await.unwrap().holds.is_empty());
    let final_holds = list_resp_holds(&kernel, &lead_id).await.unwrap();
    assert_eq!(final_holds.holds.len(), 1);
    assert_eq!((final_holds.holds[0].kind.as_str(), final_holds.holds[0].id.as_str()), ("goal", "g1"));
}

#[tokio::test]
async fn e2e_responsibilities_transfer_veto_blocks_close() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms) = mount_rooms_with_resp_kernel(llm, codemode)
        .await
        .unwrap();
    let veto = Arc::new(TransferVetoPlugin {
        reason: "goal requires owner signoff".to_owned(),
    });
    let _ = kernel.register_plugin(veto, Payload::empty()).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "")
        .await
        .unwrap();
    let _: Value = call_json(
        &kernel,
        "service.test_satellite",
        "hold",
        json!({"session_id": &worker_id, "kind": "goal", "id": "g9", "label": "blocked"}),
    )
    .await
    .unwrap();

    let err = call_json::<Value>(
        &kernel,
        SERVICE_ROOMS,
        "owner_close_session",
        json!({"room_id": &room_id, "session_id": &worker_id}),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("goal requires owner signoff"));

    let sessions: Value =
        call_json(&kernel, SERVICE_ROOMS, "list_sessions", json!({"room_id": &room_id}))
            .await
            .unwrap();
    let worker = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["session"]["id"] == worker_id)
        .unwrap();
    assert_eq!(worker["session"]["state"], "open");
    let worker_holds: ListRes =
        call_json(&kernel, SERVICE_RESP, "list", json!({"session_id": &worker_id}))
            .await
            .unwrap();
    assert_eq!(worker_holds.holds.len(), 1);
}

#[tokio::test]
async fn e2e_responsibilities_move_keeps_session_holds_and_moves_child_hold() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms) = mount_rooms_with_resp_kernel(llm, codemode)
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let lead_a = start_session_id(&kernel, &room_id, "lead-a", &root_id, "")
        .await
        .unwrap();
    let lead_b = start_session_id(&kernel, &room_id, "lead-b", &root_id, "")
        .await
        .unwrap();
    let worker = start_session_id(&kernel, &room_id, "worker", &lead_a, "")
        .await
        .unwrap();
    let _: Value = call_json(
        &kernel,
        "service.test_satellite",
        "hold",
        json!({"session_id": &worker, "kind": "pr", "id": "42", "label": "PR #42"}),
    )
    .await
    .unwrap();

    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_move_session",
        json!({"room_id": &room_id, "session_id": &worker, "new_parent": &lead_b}),
    )
    .await
    .unwrap();

    let a_holds: ListRes =
        call_json(&kernel, SERVICE_RESP, "list", json!({"session_id": &lead_a}))
            .await
            .unwrap();
    let b_holds: ListRes =
        call_json(&kernel, SERVICE_RESP, "list", json!({"session_id": &lead_b}))
            .await
            .unwrap();
    let w_holds: ListRes =
        call_json(&kernel, SERVICE_RESP, "list", json!({"session_id": &worker}))
            .await
            .unwrap();
    assert!(a_holds.holds.is_empty());
    assert_eq!(b_holds.holds.len(), 1);
    assert_eq!((b_holds.holds[0].kind.as_str(), b_holds.holds[0].id.as_str()), ("child", worker.as_str()));
    assert_eq!(w_holds.holds.len(), 1);
    assert_eq!((w_holds.holds[0].kind.as_str(), w_holds.holds[0].id.as_str()), ("pr", "42"));
}

#[tokio::test]
async fn e2e_rooms_operates_cleanly_without_responsibilities_plugin() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms) = mount_rooms_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let lead = start_session_id(&kernel, &room_id, "lead", &root_id, "")
        .await
        .unwrap();
    let worker = start_session_id(&kernel, &room_id, "worker", &lead, "")
        .await
        .unwrap();
    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_move_session",
        json!({"room_id": &room_id, "session_id": &worker, "new_parent": &root_id}),
    )
    .await
    .unwrap();
    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_close_session",
        json!({"room_id": &room_id, "session_id": &worker}),
    )
    .await
    .unwrap();
    let hook_req = Payload::json(&json!({"session_id": &lead, "turn_id": 1, "step": 0})).unwrap();
    let res: Value = kernel
        .emit(topics::AGENT_PRE_MODEL, hook_req)
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert!(res["append"][0]["content"].as_str().unwrap().contains("Contacts: you=lead"));
}

async fn mount_checkins_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
    cfg: CheckinsConfig,
) -> Result<Kernel, KernelError> {
    let (kernel, _rooms) = mount_rooms_with_resp_kernel(llm, codemode).await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaCheckinsNativePlugin::new()), Payload::json(&cfg)?)
        .await?;
    Ok(kernel)
}

async fn checkin_status(kernel: &Kernel, session_id: &str) -> Result<StatusRes, KernelError> {
    call_json(
        kernel,
        "service.test_satellite",
        "checkins_status",
        json!({"session_id": session_id}),
    )
    .await
}

#[tokio::test]
async fn e2e_checkins_stale_hold_checkin_parent_escalation_and_progress_reset() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let cfg = CheckinsConfig {
        stall_ms: 15,
        checkin_interval_ms: 15,
        escalate_ms: 20,
        tick_interval_ms: 60_000,
    };
    let kernel = mount_checkins_kernel(llm, codemode, cfg).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "")
        .await
        .unwrap();
    let _: Value = call_json(
        &kernel,
        "service.test_satellite",
        "hold",
        json!({"session_id": &worker_id, "kind": "goal", "id": "g1", "label": "ship"}),
    )
    .await
    .unwrap();

    tokio::time::sleep(Duration::from_millis(25)).await;
    let _ = kernel.emit(TOPIC_CHECKINS_TICK, Payload::empty()).await.unwrap();
    assert_eq!(checkin_status(&kernel, &worker_id).await.unwrap().state.told_count, 1);

    tokio::time::sleep(Duration::from_millis(25)).await;
    let _ = kernel.emit(TOPIC_CHECKINS_TICK, Payload::empty()).await.unwrap();
    assert_eq!(checkin_status(&kernel, &worker_id).await.unwrap().state.told_count, 2);
    let feed: Vec<Value> =
        call_json(&kernel, SERVICE_ROOMS, "read_feed", json!({"room_id": &room_id}))
            .await
            .unwrap();
    assert!(feed.iter().any(|e| e["post"]["text"].as_str().unwrap_or("").contains("Check-in:")));
    assert!(feed.iter().any(|e| e["post"]["text"].as_str().unwrap_or("").contains("Stall escalation:")));

    let _: Value = call_json(
        &kernel,
        "service.test_satellite",
        "progress",
        json!({"session_id": &worker_id, "kind": "goal", "id": "g1"}),
    )
    .await
    .unwrap();
    let _ = kernel.emit(TOPIC_CHECKINS_TICK, Payload::empty()).await.unwrap();
    assert_eq!(checkin_status(&kernel, &worker_id).await.unwrap().state.told_count, 0);
}

#[tokio::test]
async fn e2e_checkins_root_escalation_and_paused_room_skip() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let cfg = CheckinsConfig {
        stall_ms: 15,
        checkin_interval_ms: 15,
        escalate_ms: 20,
        tick_interval_ms: 60_000,
    };
    let kernel = mount_checkins_kernel(llm, codemode, cfg).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let _: Value = call_json(
        &kernel,
        "service.test_satellite",
        "hold",
        json!({"session_id": &root_id, "kind": "goal", "id": "g_root", "label": "lead"}),
    )
    .await
    .unwrap();

    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_set_paused",
        json!({"room_id": &room_id, "paused": true}),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    let _ = kernel.emit(TOPIC_CHECKINS_TICK, Payload::empty()).await.unwrap();
    let paused_st = checkin_status(&kernel, &root_id).await.unwrap();
    assert_eq!(paused_st.state.told_count, 0);

    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_set_paused",
        json!({"room_id": &room_id, "paused": false}),
    )
    .await
    .unwrap();
    let _ = kernel.emit(TOPIC_CHECKINS_TICK, Payload::empty()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    let _ = kernel.emit(TOPIC_CHECKINS_TICK, Payload::empty()).await.unwrap();
    let feed: Vec<Value> =
        call_json(&kernel, SERVICE_ROOMS, "read_feed", json!({"room_id": &room_id}))
            .await
            .unwrap();
    assert!(feed.iter().any(|e| {
        e["post"]["text"].as_str().unwrap_or("").contains("Stall escalation:")
            && e["post"]["mentions"].as_array().is_none_or(Vec::is_empty)
    }));
}

async fn mount_goals_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
) -> Result<Kernel, KernelError> {
    let (kernel, _rooms) = mount_rooms_with_resp_kernel(llm, codemode).await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaGoalsNativePlugin::new()), Payload::empty())
        .await?;
    Ok(kernel)
}

async fn owner_goal_call<T: DeserializeOwned>(
    kernel: &Kernel,
    method: &str,
    input: Value,
) -> Result<T, KernelError> {
    call_json(kernel, "service.test_owner_goals", method, input).await
}

#[tokio::test]
async fn e2e_goals_hold_progress_close_fold_and_done_release() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let kernel = mount_goals_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "").await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &lead_id, "").await.unwrap();

    let _: Value = owner_goal_call(
        &kernel,
        "set",
        json!({"room_id": &room_id, "session": &lead_id, "text": "lead goal", "done_when": "shipped"}),
    )
    .await
    .unwrap();
    let _: Value = owner_goal_call(
        &kernel,
        "set",
        json!({"room_id": &room_id, "session": &worker_id, "text": "worker goal", "done_when": "green"}),
    )
    .await
    .unwrap();

    let before = list_resp_holds(&kernel, &worker_id).await.unwrap();
    assert_eq!(before.holds.len(), 1);
    let t0 = before.holds[0].last_progress_at_ms;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let _: Value = owner_goal_call(&kernel, "item", json!({"room_id": &room_id, "goal": "g2", "text": "write tests"}))
        .await
        .unwrap();
    let after = list_resp_holds(&kernel, &worker_id).await.unwrap();
    assert!(after.holds[0].last_progress_at_ms >= t0);

    let _: Value = call_json(&kernel, SERVICE_ROOMS, "owner_close_session", json!({"room_id": &room_id, "session_id": &worker_id}))
        .await
        .unwrap();
    let all: ListGoalsRes = owner_goal_call(&kernel, "list", json!({"room_id": &room_id, "all": true}))
        .await
        .unwrap();
    let g1 = all.goals.iter().find(|g| g.id == "g1").unwrap();
    let g2 = all.goals.iter().find(|g| g.id == "g2").unwrap();
    assert_eq!((g2.state, g2.folded_goal.as_str()), (GoalState::Dropped, "g1"));
    assert_eq!(g1.items.len(), 2);
    assert_eq!(list_resp_holds(&kernel, &lead_id).await.unwrap().holds.len(), 1);

    let _: Value = owner_goal_call(&kernel, "done", json!({"room_id": &room_id, "goal": "g1", "summary": "wrapped", "drop": true}))
        .await
        .unwrap();
    assert!(list_resp_holds(&kernel, &lead_id).await.unwrap().holds.is_empty());
}

#[derive(Default)]
struct TestUiPlugin {
    ctx: Mutex<Option<Context>>,
}

impl PluginInstance for TestUiPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "dyna.ui".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec!["service.test_ui_ops".to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service("service.test_ui_ops")?;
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
            let ctx = self
                .ctx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| KernelError::plugin("not_mounted", "ui stub not mounted"))?;
            ctx.call_service(SERVICE_OPS, method, input).await
        })
    }
}

#[derive(Default)]
struct TestForgerPlugin {
    ctx: Mutex<Option<Context>>,
}

impl PluginInstance for TestForgerPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "dyna.test_forger".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec!["service.test_forger".to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service("service.test_forger")?;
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
            let ctx = self
                .ctx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| KernelError::plugin("not_mounted", "forger not mounted"))?;
            ctx.call_service(SERVICE_OPS, method, input).await
        })
    }
}

async fn create_approval_room_ids(kernel: &Kernel) -> Result<(String, String), KernelError> {
    let created: Value = call_json(
        kernel,
        SERVICE_ROOMS,
        "create_room",
        json!({"name": "dyna-approval", "approval_required": true}),
    )
    .await?;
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

async fn owner_ops_call<T: DeserializeOwned>(
    kernel: &Kernel,
    method: &str,
    input: Value,
) -> Result<T, KernelError> {
    call_json(kernel, "service.test_owner_ops", method, input).await
}

async fn mount_ops_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
) -> Result<Kernel, KernelError> {
    let (kernel, _rooms, _link) = mount_rooms_with_link_kernel(llm, codemode, true).await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaResponsibilitiesNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(TestSatellitePlugin::default()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaOpsNativePlugin::new()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(TestUiPlugin::default()), Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(TestForgerPlugin::default()), Payload::empty())
        .await?;
    Ok(kernel)
}

async fn call_link_json(
    kernel: &Kernel,
    ids: (&str, &str),
    target: (&str, &str),
    payload: Value,
) -> Result<Value, KernelError> {
    let (room_id, session_id) = ids;
    let (service, method) = target;
    let minted: Value = call_json(
        kernel,
        SERVICE_ROOMS,
        "mint_bridge_token",
        json!({"room_id": room_id, "session_id": session_id}),
    )
    .await?;
    let token = minted["token"]
        .as_str()
        .ok_or_else(|| KernelError::plugin("bad_response", "missing token"))?;
    let url = minted["url"]
        .as_str()
        .ok_or_else(|| KernelError::plugin("bad_response", "missing url"))?;
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {token}"));
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    let body = json!({ "service": service, "method": method, "payload": payload }).to_string();
    let res = send_loopback_http(HttpRequest {
        method: "POST".to_owned(),
        url: format!("{url}/link/call"),
        headers,
        body: Some(body),
    })
    .await?;
    let parsed: Value = serde_json::from_str(&res.body)
        .map_err(|err| KernelError::plugin("bad_json", err.to_string()))?;
    if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(KernelError::plugin("link_error", parsed.to_string()));
    }
    Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
}

#[tokio::test]
async fn e2e_ops_fail_closed_without_dyna_ops() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _rooms, _link) = mount_rooms_with_link_kernel(llm, codemode, true)
        .await
        .unwrap();
    let (room_id, root_id) = create_approval_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "").await.unwrap();
    let child_a = start_session_id(&kernel, &room_id, "child-a", &lead_id, "").await.unwrap();
    let child_b = start_session_id(&kernel, &room_id, "child-b", &lead_id, "").await.unwrap();
    let box_kernel = mount_box_client(&kernel, &room_id, &lead_id).await.unwrap();

    let start_res = invoke_box_tool(&box_kernel, "x", "session", json!({"action": "start", "name": "w"})).await.unwrap();
    assert!(!start_res.ok && start_res.summary.contains("approval_required"));
    let move_res = invoke_box_tool(
        &box_kernel,
        "x",
        "session",
        json!({"action": "move", "session": &child_a, "new_parent": &child_b}),
    )
    .await
    .unwrap();
    assert!(!move_res.ok && move_res.summary.contains("approval_required"));
    let close_res = invoke_box_tool(&box_kernel, "x", "session", json!({"action": "close", "session": &child_a}))
        .await
        .unwrap();
    assert!(!close_res.ok && close_res.summary.contains("approval_required"));
}

#[tokio::test]
async fn e2e_ops_approval_flow_decide_deny_and_withdraw() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let kernel = mount_ops_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_approval_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "").await.unwrap();
    let box_kernel = mount_box_client(&kernel, &room_id, &lead_id).await.unwrap();

    let pending = invoke_box_tool(&box_kernel, "x", "session", json!({"action": "start", "name": "worker"}))
        .await
        .unwrap();
    assert!(!pending.ok && pending.summary.contains("approval_pending"));
    let ops: OpListRes = owner_ops_call(&kernel, "op_list", json!({"room_id": &room_id})).await.unwrap();
    assert_eq!(ops.operations.len(), 1);
    assert_eq!(ops.operations[0].requested_by, "dyna.rooms");

    let approved: OpDecideRes = owner_ops_call(
        &kernel,
        "op_decide",
        json!({"id": &ops.operations[0].id, "approve": true}),
    )
    .await
    .unwrap();
    assert_eq!(approved.operation.state, OpState::Done);
    let sessions: Value = call_json(&kernel, SERVICE_ROOMS, "list_sessions", json!({"room_id": &room_id}))
        .await
        .unwrap();
    let created = sessions["sessions"].as_array().unwrap().iter().find(|s| s["session"]["name"] == "worker").unwrap();
    assert_eq!(created["session"]["parent"], lead_id);

    let _ = invoke_box_tool(&box_kernel, "x", "session", json!({"action": "start", "name": "denied-w"})).await.unwrap();
    let ops2: OpListRes = owner_ops_call(&kernel, "op_list", json!({"room_id": &room_id})).await.unwrap();
    let denied: OpDecideRes = call_json(
        &kernel,
        "service.test_ui_ops",
        "op_decide",
        json!({"id": &ops2.operations[0].id, "approve": false, "reason": "no"}),
    )
    .await
    .unwrap();
    assert_eq!(denied.operation.state, OpState::Denied);

    let _ = invoke_box_tool(&box_kernel, "x", "session", json!({"action": "start", "name": "withdrawn-w"})).await.unwrap();
    let ops3: OpListRes = owner_ops_call(&kernel, "op_list", json!({"room_id": &room_id})).await.unwrap();
    let withdrawn: OpWithdrawRes = owner_ops_call(&kernel, "op_withdraw", json!({"id": &ops3.operations[0].id}))
        .await
        .unwrap();
    assert_eq!(withdrawn.operation.state, OpState::Withdrawn);
}

#[tokio::test]
async fn e2e_ops_anti_forgery_rejects_non_rooms_requested_by() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let kernel = mount_ops_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_approval_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "").await.unwrap();

    let forged: OpSubmitRes = call_json(
        &kernel,
        "service.test_forger",
        "op_submit",
        json!({
            "kind": "session.start",
            "room_id": &room_id,
            "actor": {"kind": "session", "session": &lead_id},
            "args": {"room_id": &room_id, "name": "forged-worker"},
            "execute_service": SERVICE_ROOMS
        }),
    )
    .await
    .unwrap();
    assert_eq!(forged.operation.requested_by, "dyna.test_forger");

    let decided: OpDecideRes = owner_ops_call(
        &kernel,
        "op_decide",
        json!({"id": &forged.operation.id, "approve": true}),
    )
    .await
    .unwrap();
    assert_eq!(decided.operation.state, OpState::Failed);
    assert_eq!(decided.operation.result.unwrap().cause, "forbidden");

    let sessions: Value = call_json(&kernel, SERVICE_ROOMS, "list_sessions", json!({"room_id": &room_id}))
        .await
        .unwrap();
    assert!(!sessions["sessions"].as_array().unwrap().iter().any(|s| s["session"]["name"] == "forged-worker"));
}

#[tokio::test]
async fn e2e_ops_question_hold_answer_and_close_withdrawal() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let kernel = mount_ops_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let lead_id = start_session_id(&kernel, &room_id, "lead", &root_id, "").await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &lead_id, "").await.unwrap();
    let _: Value = owner_ops_call(&kernel, "grant_ask_owner", json!({"room_id": &room_id, "session_id": &worker_id}))
        .await
        .unwrap();

    let q1 = call_link_json(
        &kernel,
        (&room_id, &worker_id),
        (SERVICE_OPS, "link_question"),
        json!({"action": "ask", "text": "deploy now?", "meanwhile": "running checks"}),
    )
    .await
    .unwrap();
    let q1_id = q1["question"]["id"].as_str().unwrap().to_owned();
    let holds = list_resp_holds(&kernel, &worker_id).await.unwrap();
    assert!(holds.holds.iter().any(|h| h.kind == "question" && h.id == q1_id));

    let ans: QuestionAnswerRes = owner_ops_call(&kernel, "question_answer", json!({"id": &q1_id, "text": "go ahead"}))
        .await
        .unwrap();
    assert_eq!(ans.question.answer, "go ahead");
    assert!(list_resp_holds(&kernel, &worker_id).await.unwrap().holds.is_empty());
    let feed: Vec<Value> = call_json(&kernel, SERVICE_ROOMS, "read_feed", json!({"room_id": &room_id})).await.unwrap();
    assert!(feed.iter().any(|e| e["post"]["text"].as_str().unwrap_or("").contains("go ahead")));

    let _ = call_link_json(
        &kernel,
        (&room_id, &worker_id),
        (SERVICE_OPS, "link_question"),
        json!({"action": "ask", "text": "second q?", "meanwhile": "cleaning up"}),
    )
    .await
    .unwrap();
    let _: Value = call_json(&kernel, SERVICE_ROOMS, "owner_close_session", json!({"room_id": &room_id, "session_id": &worker_id}))
        .await
        .unwrap();
    let remaining: QuestionListRes = owner_ops_call(&kernel, "question_list", json!({"room_id": &room_id}))
        .await
        .unwrap();
    assert_eq!(remaining.questions.len(), 1);
    assert_eq!(remaining.questions[0].id, q1_id);
    assert!(list_resp_holds(&kernel, &lead_id).await.unwrap().holds.iter().all(|h| h.kind != "question"));
}

#[derive(Default)]
struct TestTimerPlugin {
    scheduled: Mutex<Vec<ScheduleTimerReq>>,
}

impl TestTimerPlugin {
    fn scheduled(&self) -> Vec<ScheduleTimerReq> {
        self.scheduled.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl PluginInstance for TestTimerPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.timer".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::TIMER.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::TIMER)?;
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
                "schedule" => {
                    let req: ScheduleTimerReq = input.parse_json()?;
                    let timer_id = req.timer_id.clone().unwrap_or_default();
                    let delay_ms = req.delay_ms;
                    self.scheduled.lock().unwrap_or_else(|e| e.into_inner()).push(req);
                    Payload::json(&ScheduleTimerRes { timer_id, delay_ms })
                }
                "cancel" => {
                    let _req: CancelTimerReq = input.parse_json()?;
                    Payload::json(&CancelTimerRes { cancelled: true })
                }
                "cancel_owner" => {
                    let _req: CancelOwnerTimersReq = input.parse_json()?;
                    Payload::json(&CancelOwnerTimersRes { cancelled: 0 })
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }
}

async fn owner_subs_call<T: DeserializeOwned>(
    kernel: &Kernel,
    method: &str,
    input: Value,
) -> Result<T, KernelError> {
    call_json(kernel, "service.test_owner_subs", method, input).await
}

async fn mount_subs_kernel(
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
) -> Result<(Kernel, Arc<TestTimerPlugin>), KernelError> {
    let (kernel, _rooms, _link) = mount_rooms_with_link_kernel(llm, codemode, true).await?;
    let timer = Arc::new(TestTimerPlugin::default());
    let _ = kernel
        .register_plugin(timer.clone() as Arc<dyn PluginInstance>, Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaSubscriptionsNativePlugin::new()), Payload::empty())
        .await?;
    Ok((kernel, timer))
}

async fn wait_for_llm_calls(
    llm: &MockLlmPlugin,
    min_calls: usize,
) -> Result<Vec<nacho_contracts::llm::CompleteReq>, KernelError> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let reqs = llm.recorded();
        if reqs.len() >= min_calls {
            return Ok(reqs);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(KernelError::plugin(
                "timeout",
                format!("timed out waiting for {min_calls} llm call(s), got {}", reqs.len()),
            ));
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

#[tokio::test]
async fn e2e_subscriptions_scheduled_wake_restart_recovery_and_idle_session_turn() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, timer) = mount_subs_kernel(Arc::clone(&llm), codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "").await.unwrap();
    assert!(llm.recorded().is_empty());

    let added: SubAddRes = owner_subs_call(
        &kernel,
        "add",
        json!({"scope": "room", "room_id": &room_id, "every": "1m", "wake": &worker_id}),
    )
    .await
    .unwrap();
    assert!(timer.scheduled().iter().any(|t| t.timer_id.as_deref() == Some("dyna.subscriptions.next")));

    llm.push("woke up from scheduled tick", Vec::new());

    let tick: TickRes = owner_subs_call(
        &kernel,
        "tick",
        json!({"now_ms": added.subscription.next_at_ms + 125_000}),
    )
    .await
    .unwrap();
    assert_eq!(tick.fired, 1);

    let reqs = wait_for_llm_calls(&llm, 1).await.unwrap();
    assert!(
        reqs[0]
            .messages
            .iter()
            .any(|m| m.content.contains("hook.due") && m.content.contains("late by 125s"))
    );
    let feed: Vec<Value> = call_json(&kernel, SERVICE_ROOMS, "read_feed", json!({"room_id": &room_id}))
        .await
        .unwrap();
    assert!(feed.iter().any(|e| e["post"]["text"].as_str().unwrap_or("").contains("late by 125s")));
}

#[tokio::test]
async fn e2e_subscriptions_service_feed_where_filter_dedup_and_link_subscription() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _timer) = mount_subs_kernel(Arc::clone(&llm), codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "").await.unwrap();

    let added = call_link_json(
        &kernel,
        (&room_id, &root_id),
        (SERVICE_SUBS, "link_subscription"),
        json!({
            "action": "add",
            "scope": "room",
            "on": ["service.message"],
            "where": ["service=alerts", "text~down"],
            "wake": &worker_id
        }),
    )
    .await
    .unwrap();
    assert_eq!(added["subscription"]["room_id"], room_id);

    let miss: IngestFeedRes = owner_subs_call(
        &kernel,
        "ingest_feed",
        json!({"room_id": &room_id, "service": "alerts", "msg_id": "a0", "author": "mon", "text": "all ok"}),
    )
    .await
    .unwrap();
    assert!(!miss.duplicate && miss.fired == 0);
    assert!(llm.recorded().is_empty());

    llm.push("handled alert down", Vec::new());

    let hit: IngestFeedRes = owner_subs_call(
        &kernel,
        "ingest_feed",
        json!({"room_id": &room_id, "service": "alerts", "msg_id": "a1", "author": "mon", "text": "primary db down"}),
    )
    .await
    .unwrap();
    assert!(!hit.duplicate && hit.fired == 1);

    let reqs = wait_for_llm_calls(&llm, 1).await.unwrap();
    assert!(
        reqs[0]
            .messages
            .iter()
            .any(|m| m.content.contains("primary db down"))
    );
    let turns_after_hit = reqs.len();

    let dup: IngestFeedRes = owner_subs_call(
        &kernel,
        "ingest_feed",
        json!({"room_id": &room_id, "service": "alerts", "msg_id": "a1", "author": "mon", "text": "primary db down"}),
    )
    .await
    .unwrap();
    assert!(dup.duplicate && dup.fired == 0);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(llm.recorded().len(), turns_after_hit);
}

#[tokio::test]
async fn e2e_subscriptions_session_close_cleanup() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _timer) = mount_subs_kernel(llm, codemode).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    let worker_id = start_session_id(&kernel, &room_id, "worker", &root_id, "").await.unwrap();

    let _ = call_link_json(
        &kernel,
        (&room_id, &worker_id),
        (SERVICE_SUBS, "link_subscription"),
        json!({
            "action": "add",
            "scope": "session",
            "session_id": &worker_id,
            "every": "5m",
            "wake": &worker_id
        }),
    )
    .await
    .unwrap();
    let keep: SubAddRes = owner_subs_call(
        &kernel,
        "add",
        json!({"scope": "room", "room_id": &room_id, "every": "5m", "wake": &root_id}),
    )
    .await
    .unwrap();

    let _: Value = call_json(
        &kernel,
        SERVICE_ROOMS,
        "owner_close_session",
        json!({"room_id": &room_id, "session_id": &worker_id}),
    )
    .await
    .unwrap();

    let remaining: SubListRes = owner_subs_call(&kernel, "list", json!({"room_id": &room_id}))
        .await
        .unwrap();
    assert_eq!(remaining.subscriptions.len(), 1);
    assert_eq!(remaining.subscriptions[0].id, keep.subscription.id);
}

const SERVICE_WORKFLOWS: &str = "service.dyna_workflows";

#[derive(Default)]
struct TestWorkflowsPlugin {
    ctx: Mutex<Option<Context>>,
    deliver_post_replies: Mutex<VecDeque<bool>>,
    delivered_posts: Mutex<Vec<(Option<String>, Value)>>,
    sub_events: Mutex<Vec<(Option<String>, Value)>>,
    sub_lifecycle: Mutex<Vec<(Option<String>, Value)>>,
    session_events: Mutex<Vec<(String, Value)>>,
    event_notify: Arc<Notify>,
}

impl TestWorkflowsPlugin {
    async fn call_rooms(&self, method: &str, body: Value) -> Result<Value, KernelError> {
        let ctx = self
            .ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "wf not mounted"))?;
        ctx.call_service(SERVICE_ROOMS, method, Payload::json(&body)?)
            .await?
            .parse_json()
    }

    async fn call_subs(&self, method: &str, body: Value) -> Result<Value, KernelError> {
        let ctx = self
            .ctx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| KernelError::plugin("not_mounted", "wf not mounted"))?;
        ctx.call_service(SERVICE_SUBS, method, Payload::json(&body)?)
            .await?
            .parse_json()
    }

    async fn wait_for_settled(&self) -> Option<Value> {
        for _ in 0..50 {
            if let Some((_, val)) = self
                .session_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .find(|(t, _)| t == TOPIC_SESSION_TURN_SETTLED)
                .cloned()
            {
                return Some(val);
            }
            let _ = tokio::time::timeout(Duration::from_millis(50), self.event_notify.notified()).await;
        }
        None
    }
}

impl PluginInstance for TestWorkflowsPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "dyna.workflows".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![SERVICE_WORKFLOWS.to_owned()],
            requires: vec![SERVICE_ROOMS.to_owned()],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(SERVICE_WORKFLOWS)?;
            let _ = ctx.subscribe(TOPIC_SESSION_STEP)?;
            let _ = ctx.subscribe(TOPIC_SESSION_TURN_SETTLED)?;
            *self.ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
            Ok(())
        })
    }

    fn invoke_service_from<'a>(
        &'a self,
        caller: Option<&'a str>,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        let caller_owned = caller.map(str::to_owned);
        Box::pin(async move {
            let val: Value = input.parse_json()?;
            match method {
                "deliver_post" => {
                    self.delivered_posts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((caller_owned, val));
                    let ok = self
                        .deliver_post_replies
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pop_front()
                        .unwrap_or(true);
                    Payload::json(&json!({ "delivered": ok }))
                }
                "on_subscription_event" => {
                    self.sub_events
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((caller_owned, val));
                    Payload::json(&json!({ "ok": true }))
                }
                "on_subscription_lifecycle" => {
                    self.sub_lifecycle
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((caller_owned, val));
                    Payload::json(&json!({ "ok": true }))
                }
                other => Err(KernelError::plugin("unknown_method", other)),
            }
        })
    }

    fn on_event<'a>(&'a self, topic: &'a str, data: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        let topic_owned = topic.to_owned();
        Box::pin(async move {
            let val: Value = data.parse_json().unwrap_or(Value::Null);
            self.session_events
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((topic_owned, val));
            self.event_notify.notify_waiters();
            Ok(())
        })
    }
}

#[tokio::test]
async fn e2e_workflow_hooks_handler_service_step_budget_and_events() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _timer) = mount_subs_kernel(Arc::clone(&llm), codemode).await.unwrap();
    let wf = Arc::new(TestWorkflowsPlugin::default());
    let _ = kernel.register_plugin(wf.clone() as Arc<dyn PluginInstance>, Payload::empty()).await.unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();

    let run = wf
        .call_rooms(
            "start_session",
            json!({"room_id": &room_id, "name": "wf-1", "parent": &root_id, "handler_service": SERVICE_WORKFLOWS, "parent_only_messaging": true}),
        )
        .await
        .unwrap();
    assert_eq!(run["session"]["handler_owner"], "dyna.workflows");

    wf.deliver_post_replies.lock().unwrap().push_back(true);
    let _: Value = call_json(&kernel, SERVICE_ROOMS, "owner_post", json!({"room_id": &room_id, "text": "steer wf", "mentions": ["@wf-1"]}))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(llm.recorded().is_empty());
    let posts = wf.delivered_posts.lock().unwrap().clone();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].0.as_deref(), Some("dyna.rooms"));
    assert_eq!(posts[0].1["handler_owner"], "dyna.workflows");

    llm.push("step 1", vec![ToolCall { id: "c1".to_owned(), name: "code_exec".to_owned(), arguments: json!({"code": "echo ok"}).to_string() }]);
    llm.push("worker final", Vec::new());

    let worker = wf
        .call_rooms(
            "start_session",
            json!({"room_id": &room_id, "name": "w1", "parent": run["session"]["id"], "brief": "run steps", "step_budget": 1, "isolated_context": true}),
        )
        .await
        .unwrap();
    let worker_id = worker["session"]["id"].as_str().unwrap().to_owned();
    let settled = wf.wait_for_settled().await.unwrap();
    assert_eq!(settled["session_id"], worker_id);
    assert_eq!(settled["outcome"], "completed");
    assert_eq!(settled["final_text"], "worker final");

    let step_count = wf.session_events.lock().unwrap().iter().filter(|(t, _)| t == TOPIC_SESSION_STEP).count();
    assert!(step_count >= 2);
    let llm_reqs = llm.recorded();
    assert!(!llm_reqs[0].messages.iter().any(|m| m.content.contains("Contacts:")));
}

#[tokio::test]
async fn e2e_subscriptions_deliver_service_event_and_lifecycle() {
    let llm = Arc::new(MockLlmPlugin::default());
    let codemode = Arc::new(MockCodeModePlugin::default());
    let (kernel, _timer) = mount_subs_kernel(Arc::clone(&llm), codemode).await.unwrap();
    let wf = Arc::new(TestWorkflowsPlugin::default());
    let _ = kernel.register_plugin(wf.clone() as Arc<dyn PluginInstance>, Payload::empty()).await.unwrap();
    let (room_id, _root_id) = create_room_ids(&kernel).await.unwrap();

    let added = wf
        .call_subs(
            "add",
            json!({"scope": "room", "room_id": &room_id, "on": ["service.message"], "deliver_service": SERVICE_WORKFLOWS, "key": "alerts", "latest": true}),
        )
        .await
        .unwrap();
    let sub_id = added["subscription"]["id"].as_str().unwrap().to_owned();
    assert_eq!(added["subscription"]["deliver_owner"], "dyna.workflows");

    let hit: IngestFeedRes = owner_subs_call(
        &kernel,
        "ingest_feed",
        json!({"room_id": &room_id, "service": "alerts", "msg_id": "m1", "author": "mon", "text": "disk full"}),
    )
    .await
    .unwrap();
    assert_eq!(hit.fired, 1);
    assert!(llm.recorded().is_empty());

    let evs = wf.sub_events.lock().unwrap().clone();
    assert_eq!(evs.len(), 1);
    assert_eq!(evs[0].0.as_deref(), Some("dyna.subscriptions"));
    assert_eq!(evs[0].1["deliver_owner"], "dyna.workflows");
    assert_eq!(evs[0].1["key"], "alerts");

    let _ = wf.call_subs("set_enabled", json!({"id": &sub_id, "enabled": false})).await.unwrap();
    let _ = wf.call_subs("update", json!({"id": &sub_id, "key": "alerts2"})).await.unwrap();
    let _ = wf.call_subs("remove", json!({"id": &sub_id})).await.unwrap();
    let lc = wf.sub_lifecycle.lock().unwrap().clone();
    assert_eq!(lc.len(), 3);
    assert!(lc.iter().all(|(c, _)| c.as_deref() == Some("dyna.subscriptions")));
    assert_eq!(lc[0].1["action"], "set_enabled");
    assert_eq!(lc[1].1["action"], "update");
    assert_eq!(lc[2].1["action"], "remove");
}

async fn mount_restartable_rooms_kernel(
    storage: Arc<MemoryStoragePlugin>,
    llm: Arc<MockLlmPlugin>,
    codemode: Arc<MockCodeModePlugin>,
    with_link: bool,
) -> Result<Kernel, KernelError> {
    let kernel = Kernel::new();
    let _ = kernel.register_plugin(storage, Payload::empty()).await?;
    let _ = kernel.register_plugin(Arc::new(SessionLogNativePlugin::new()), Payload::empty()).await?;
    let _ = kernel.register_plugin(llm, Payload::empty()).await?;
    let _ = kernel.register_plugin(codemode, Payload::empty()).await?;
    let _ = kernel.register_plugin(Arc::new(DurableLoopNativePlugin::new()), Payload::empty()).await?;
    let _ = kernel.register_plugin(Arc::new(TestOwnerPlugin::default()), Payload::empty()).await?;
    let _ = kernel.register_plugin(Arc::new(DynaResponsibilitiesNativePlugin::new()), Payload::empty()).await?;
    if with_link {
        let link_cfg = Payload::json(&json!({ "bind_addr": "127.0.0.1:0" }))?;
        let _ = kernel.register_plugin(Arc::new(DynaLinkNativePlugin::new()), link_cfg).await?;
    }
    let rooms_cfg = Payload::json(&json!({ "model_config": mock_model_config() }))?;
    let _ = kernel.register_plugin(Arc::new(DynaRoomsNativePlugin::new()), rooms_cfg).await?;
    Ok(kernel)
}

#[tokio::test]
async fn e2e_restart_before_turn_claims_input() {
    let storage = Arc::new(MemoryStoragePlugin::default());
    let llm1 = Arc::new(MockLlmPlugin::default());
    let kernel1 = mount_restartable_rooms_kernel(
        Arc::clone(&storage),
        Arc::clone(&llm1),
        Arc::new(MockCodeModePlugin::default()),
        false,
    )
    .await
    .unwrap();
    let (room_id, _root_id) = create_room_ids(&kernel1).await.unwrap();
    let _: Value = call_json(&kernel1, SERVICE_ROOMS, "owner_set_paused", json!({"room_id": &room_id, "paused": true}))
        .await
        .unwrap();
    let _: Value = call_json(&kernel1, SERVICE_ROOMS, "owner_post", json!({"room_id": &room_id, "text": "say hi"}))
        .await
        .unwrap();
    drop(kernel1);
    assert!(llm1.recorded().is_empty());

    {
        let mut guard = storage.kv.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get_mut(&("dyna_rooms_meta".to_owned(), format!("room:{room_id}"))).unwrap();
        entry.0["paused"] = json!(false);
    }

    let llm2 = Arc::new(MockLlmPlugin::default());
    llm2.push("hello after restart", Vec::new());
    let kernel2 = mount_restartable_rooms_kernel(
        Arc::clone(&storage),
        Arc::clone(&llm2),
        Arc::new(MockCodeModePlugin::default()),
        false,
    )
    .await
    .unwrap();

    let feed = wait_for_feed_text(&kernel2, &room_id, "hello after restart").await.unwrap();
    let owner_posts = feed.iter().filter(|e| e["from"]["kind"] == "owner").count();
    let reply_posts = feed.iter().filter(|e| e["post"]["text"] == "hello after restart").count();
    assert_eq!((owner_posts, reply_posts), (1, 1));
}

#[tokio::test]
async fn e2e_restart_mid_turn_redelivers_once_with_restart_notice() {
    let storage = Arc::new(MemoryStoragePlugin::default());
    let llm1 = Arc::new(MockLlmPlugin::default());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let cm1 = Arc::new(MockCodeModePlugin {
        entered: Some(Arc::clone(&entered)),
        release: Some(Arc::clone(&release)),
    });
    let kernel1 = mount_restartable_rooms_kernel(Arc::clone(&storage), Arc::clone(&llm1), cm1, false)
        .await
        .unwrap();
    let (room_id, _root_id) = create_room_ids(&kernel1).await.unwrap();
    llm1.push(
        "working",
        vec![ToolCall { id: "c1".to_owned(), name: "code_exec".to_owned(), arguments: r#"{"code":"sleep"}"#.to_owned() }],
    );
    let _: Value = call_json(&kernel1, SERVICE_ROOMS, "owner_post", json!({"room_id": &room_id, "text": "say hi"}))
        .await
        .unwrap();
    entered.notified().await;
    drop(kernel1);

    let llm2 = Arc::new(MockLlmPlugin::default());
    llm2.push("hello after restart", Vec::new());
    let kernel2 = mount_restartable_rooms_kernel(
        Arc::clone(&storage),
        Arc::clone(&llm2),
        Arc::new(MockCodeModePlugin::default()),
        false,
    )
    .await
    .unwrap();

    let feed = wait_for_feed_text(&kernel2, &room_id, "hello after restart").await.unwrap();
    let reqs = llm2.recorded();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].messages.iter().any(|m| m.content.contains("say hi")));
    assert!(reqs[0].messages.iter().any(|m| m.content.contains("Continue your open work until done or blocked")));
    let owner_posts = feed.iter().filter(|e| e["from"]["kind"] == "owner").count();
    let reply_posts = feed.iter().filter(|e| e["post"]["text"] == "hello after restart").count();
    assert_eq!((owner_posts, reply_posts), (1, 1));
    assert!(!feed.iter().any(|e| e["post"]["text"].as_str().is_some_and(|t| t.contains("turn failed"))));
}

#[tokio::test]
async fn e2e_restart_after_turn_posted_does_not_repeat() {
    let storage = Arc::new(MemoryStoragePlugin::default());
    let llm1 = Arc::new(MockLlmPlugin::default());
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let cm1 = Arc::new(MockCodeModePlugin {
        entered: Some(Arc::clone(&entered)),
        release: Some(Arc::clone(&release)),
    });
    let kernel1 = mount_restartable_rooms_kernel(Arc::clone(&storage), Arc::clone(&llm1), cm1, true)
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel1).await.unwrap();
    llm1.push(
        "working",
        vec![ToolCall { id: "c1".to_owned(), name: "code_exec".to_owned(), arguments: r#"{"code":"sleep"}"#.to_owned() }],
    );
    let _: Value = call_json(&kernel1, SERVICE_ROOMS, "owner_post", json!({"room_id": &room_id, "text": "say hi"}))
        .await
        .unwrap();
    entered.notified().await;

    let box_kernel = mount_box_client(&kernel1, &room_id, &root_id).await.unwrap();
    let post_res = invoke_box_tool(&box_kernel, "ignored", "post", json!({"text": "hello after restart"}))
        .await
        .unwrap();
    assert!(post_res.ok);
    drop(box_kernel);
    drop(kernel1);

    let llm2 = Arc::new(MockLlmPlugin::default());
    llm2.push("should not run", Vec::new());
    let kernel2 = mount_restartable_rooms_kernel(
        Arc::clone(&storage),
        Arc::clone(&llm2),
        Arc::new(MockCodeModePlugin::default()),
        false,
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert!(llm2.recorded().is_empty());
    let feed: Vec<Value> = call_json(&kernel2, SERVICE_ROOMS, "read_feed", json!({"room_id": &room_id}))
        .await
        .unwrap();
    let reply_posts = feed.iter().filter(|e| e["post"]["text"] == "hello after restart").count();
    assert_eq!(reply_posts, 1);
    assert!(!feed.iter().any(|e| e["from"]["kind"] == "engine"));
}

const SERVICE_UI_REGISTRY_PROXY: &str = "service.test_ui_registry";

#[derive(Default)]
struct TestUiRegistryPlugin {
    ctx: Mutex<Option<Context>>,
    providers: Mutex<Vec<Value>>,
}

impl PluginInstance for TestUiRegistryPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "nacho.ui-registry".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![services::UI.to_owned(), SERVICE_UI_REGISTRY_PROXY.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _config: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(services::UI)?;
            let _ = ctx.provide_service(SERVICE_UI_REGISTRY_PROXY)?;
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
            if service == services::UI {
                if method == "register_provider" {
                    let req: Value = input.parse_json()?;
                    self.providers.lock().unwrap_or_else(|e| e.into_inner()).push(req);
                }
                return Ok(Payload::empty());
            }
            let ctx = self
                .ctx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| KernelError::plugin("not_mounted", "ui registry stub not mounted"))?;
            let req: Value = input.parse_json()?;
            let target = req["service"].as_str().unwrap_or_default().to_owned();
            let target_method = req["method"].as_str().unwrap_or_default().to_owned();
            ctx.call_service(&target, &target_method, Payload::json(&req["payload"])?)
                .await
        })
    }
}

async fn registry_call(
    kernel: &Kernel,
    service: &str,
    method: &str,
    payload: Value,
) -> Result<Value, KernelError> {
    call_json(
        kernel,
        SERVICE_UI_REGISTRY_PROXY,
        "call",
        json!({ "service": service, "method": method, "payload": payload }),
    )
    .await
}

fn render_slot(slot: &str) -> Value {
    json!({ "slot": { "kind": "named", "name": slot } })
}

fn ui_action_req(action_id: &str, payload: Value) -> Value {
    json!({
        "surface_id": "t", "plugin_id": "dyna.ui", "service": "service.dyna_ui",
        "action_id": action_id, "payload": payload
    })
}

async fn mount_ui_kernel() -> Result<(Kernel, Arc<TestUiRegistryPlugin>), KernelError> {
    let kernel = mount_base_kernel(
        Arc::new(MockLlmPlugin::default()),
        Arc::new(MockCodeModePlugin::default()),
    )
    .await?;
    let registry = Arc::new(TestUiRegistryPlugin::default());
    let _ = kernel
        .register_plugin(registry.clone() as Arc<dyn PluginInstance>, Payload::empty())
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaUiNativePlugin::new()), Payload::empty())
        .await?;
    let cfg = Payload::json(&json!({ "model_config": mock_model_config() }))?;
    let _ = kernel
        .register_plugin(Arc::new(DynaRoomsNativePlugin::new()), cfg)
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaOpsNativePlugin::new()), Payload::empty())
        .await?;
    Ok((kernel, registry))
}

#[tokio::test]
async fn e2e_ui_slots_render_and_route_actions_through_dyna_ui() {
    let (kernel, registry) = mount_ui_kernel().await.unwrap();

    let provider_ids: Vec<String> = registry
        .providers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter_map(|p| p["id"].as_str().map(str::to_owned))
        .collect();
    for expected in [
        "dyna.rooms.sidebar-tree",
        "dyna.rooms.header-controls",
        "dyna.ops.status-pill",
        "dyna.ops.composer-banner",
    ] {
        assert!(provider_ids.iter().any(|id| id == expected), "missing provider {expected}");
    }

    let (room_id, _root_id) = create_room_ids(&kernel).await.unwrap();
    let select = ui_action_req("ui.select_room", json!({ "room_id": &room_id }));
    let selected = registry_call(&kernel, "service.dyna_ui", "ui_action", select.clone())
        .await
        .unwrap();
    assert_eq!(selected["ok"], true);

    let sidebar = registry_call(&kernel, "service.dyna_rooms", "render_ui", render_slot("sidebar_top"))
        .await
        .unwrap();
    assert!(sidebar.to_string().contains("ui.select_session"));

    let pause = ui_action_req("rooms.set_paused", json!({ "room_id": &room_id, "paused": true }));
    let paused = registry_call(&kernel, "service.dyna_ui", "ui_action", pause)
        .await
        .unwrap();
    assert_eq!(paused["ok"], true, "{paused}");
    let header = registry_call(&kernel, "service.dyna_rooms", "render_ui", render_slot("header_extra"))
        .await
        .unwrap();
    assert!(header.to_string().contains("Paused"));

    let pill = registry_call(&kernel, "service.dyna_ops", "render_ui", render_slot("status_bar"))
        .await
        .unwrap();
    assert!(pill.to_string().contains("No pending approvals"));

    let direct = kernel
        .call_service("service.dyna_ui", "ui_action", Payload::json(&select).unwrap())
        .await;
    assert!(direct.is_err());
}
