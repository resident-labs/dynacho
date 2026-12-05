use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dyna_accounts_contracts::{
    ACCOUNT_CLEAR_LIMIT, ACQUIRE_ACCOUNT, AccountOutcome, AccountProvider, AccountState,
    AccountSummary, AcquireAccountReq, AcquireAccountRes, CLEAR_SESSION_AFFINITY, LIST_ACCOUNTS,
    ListAccountsReq, ListAccountsRes, ModelOption, ProviderCapability, REGISTER_PROVIDER,
    REPORT_OUTCOME, ReportOutcomeReq, ReportOutcomeRes, SET_ACCOUNT_STATE, SetAccountStateReq,
    UNREGISTER_PLUGIN, UPSERT_ACCOUNT, UpsertAccountReq,
};
use nacho_contracts::agent::PreModelMessage;
use nacho_contracts::runtime::{
    METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL, METHOD_SANDBOX_LIST_TOOLS,
};
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;

use crate::acp::AcpClient;
use crate::client::SessionClient;
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::{
    ACCOUNTS_SERVICE, RUNTIMES_SERVICE, SERVICE, SESSION_SERVICE, STORAGE_SERVICE, TOOLS_SERVICE,
};
use crate::turn::{AgentCliState, ClientFactory, TOPIC_AGENT_CLI_MCP_SERVERS};
use crate::vendor::{AcpVendor, LaunchContext, TurnErrorKind, VendorLaunchSpec};

const FAKE_SANDBOX_SERVICE: &str = "service.runtime.fake_sandbox";

mod acp_and_turn;
mod acp_quota;
mod cli_codemode;
mod cold_cancel;
mod agy;
mod agy_quota_warning;
mod attachments;
mod builtins_lockdown;
mod claude;
mod external_turn;
mod installer;
mod login_isolation;
mod mcp_and_accounts;
mod process_stream;
mod reserved_account_id;
mod session_binding;
mod usage_sync;
mod vibe;

#[derive(Default)]
struct ToolInvokeGate {
    entered: Notify,
    release: Notify,
}

struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    accounts: Mutex<BTreeMap<String, AccountSummary>>,
    preferred: Mutex<BTreeMap<String, String>>,
    fail_affinity_clear: Mutex<bool>,
    fail_accounts_list: Mutex<bool>,
    fail_kv_get: Mutex<Option<String>>,
    fail_kv_put: Mutex<Option<String>>,
    fail_refusal_write: bool,
    calls: Mutex<Vec<(String, String, Value)>>,
    events: Mutex<Vec<(String, Value)>>,
    session_events: Mutex<Vec<Value>>,
    runtimes: Mutex<Vec<Value>>,
    thread_sandboxes: Mutex<BTreeMap<String, String>>,
    tool_defs: Mutex<Vec<Value>>,
    tool_invoke_gate: Option<Arc<ToolInvokeGate>>,
    abandoned_gate: Mutex<Option<Arc<ToolInvokeGate>>>,
    code_description: Mutex<Option<String>>,
    boxed_call_reply: Mutex<Option<Result<Value, HostError>>>,
    flush_gate: Mutex<Option<Arc<ToolInvokeGate>>>,
    fail_flush: Mutex<bool>,
    session_tool_modes: Mutex<BTreeMap<String, String>>,
    extra_mcp_servers: Mutex<Vec<Value>>,
    mcp_server_override: Mutex<Option<Vec<Value>>>,
    mcp_exclusions: Mutex<Vec<String>>,
    acp_admission_reply: Mutex<Option<Result<Value, HostError>>>,
    pre_model_messages: Mutex<Vec<PreModelMessage>>,
    system_prompt: Mutex<Option<String>>,
    loop_turn_detail: Mutex<Option<String>>,
    now: AtomicI64,
}

impl FakeHost {
    fn new() -> Self {
        Self {
            kv: Mutex::new(BTreeMap::new()),
            accounts: Mutex::new(BTreeMap::new()),
            preferred: Mutex::new(BTreeMap::new()),
            fail_affinity_clear: Mutex::new(false),
            fail_accounts_list: Mutex::new(false),
            fail_kv_get: Mutex::new(None),
            fail_kv_put: Mutex::new(None),
            fail_refusal_write: false,
            calls: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
            session_events: Mutex::new(Vec::new()),
            runtimes: Mutex::new(vec![json!({
                "id": "fake-sandbox",
                "plugin_id": "test.fake-sandbox",
                "service": FAKE_SANDBOX_SERVICE,
                "label": "Fake Sandbox",
                "icon": "box",
                "description": "test sandbox",
                "priority": 50,
                "readiness": "ready"
            })]),
            thread_sandboxes: Mutex::new(BTreeMap::new()),
            tool_defs: Mutex::new(vec![json!({
                "name": "read_file",
                "description": "host read",
                "parameters": { "type": "object" }
            })]),
            tool_invoke_gate: None,
            abandoned_gate: Mutex::new(None),
            code_description: Mutex::new(None),
            boxed_call_reply: Mutex::new(None),
            flush_gate: Mutex::new(None),
            fail_flush: Mutex::new(false),
            session_tool_modes: Mutex::new(BTreeMap::new()),
            extra_mcp_servers: Mutex::new(Vec::new()),
            mcp_server_override: Mutex::new(None),
            mcp_exclusions: Mutex::new(Vec::new()),
            acp_admission_reply: Mutex::new(None),
            pre_model_messages: Mutex::new(Vec::new()),
            system_prompt: Mutex::new(None),
            loop_turn_detail: Mutex::new(None),
            now: AtomicI64::new(1_700_000_000),
        }
    }

    fn calls_to(&self, service: &str, method: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(s, m, _)| s == service && m == method)
            .map(|(_, _, v)| v.clone())
            .collect()
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (STORAGE_SERVICE, _) => self.storage(method, input),
            (SESSION_SERVICE, "append_event") => self.append_session_event(input),
            (FAKE_SANDBOX_SERVICE, METHOD_SANDBOX_ENSURE) => Ok(json!({
                "session_id": input["session_id"],
                "runtime_id": "fake-sandbox",
                "ready": true,
            })),
            (FAKE_SANDBOX_SERVICE, METHOD_SANDBOX_LIST_TOOLS) => Ok(json!({ "tools": [] })),
            (FAKE_SANDBOX_SERVICE, METHOD_SANDBOX_INVOKE_TOOL) => {
                Ok(tool_invoke_ok("sandbox", &input))
            }
            (FAKE_SANDBOX_SERVICE, "compute_status") => Ok(json!({
                "session_id": input["session_id"],
                "runtime_id": "fake-sandbox",
                "state": "awake",
            })),
            (FAKE_SANDBOX_SERVICE, "clear") => Ok(json!({
                "session_id": input["session_id"],
                "cleared": true,
            })),
            (TOOLS_SERVICE, _) => self.tools_service(method, input),
            (RUNTIMES_SERVICE, "get_thread_sandbox") => {
                let sid = input["session_id"].as_str().unwrap_or_default();
                let runtime_id = self.thread_sandboxes.lock().unwrap().get(sid).cloned();
                Ok(json!({ "session_id": sid, "runtime_id": runtime_id }))
            }
            (RUNTIMES_SERVICE, "list") => Ok(json!({
                "runtimes": self.runtimes.lock().unwrap().clone(),
                "default_runtime_id": "local",
            })),
            (RUNTIMES_SERVICE, METHOD_SANDBOX_ENSURE) => Ok(json!({
                "session_id": input["session_id"], "runtime_id": "fake-sandbox",
                "ready": true, "instance_id": "fake-box",
            })),
            (RUNTIMES_SERVICE, _) => Ok(Value::Null),
            (ACCOUNTS_SERVICE, _) => self.accounts_service(method, input),
            (nacho_contracts::services::LOOP, "turn_status") => encode(&nacho_contracts::tools::TurnStatusRes {
                session_id: input["session_id"].as_str().unwrap_or_default().to_owned(),
                running: false,
                step: 0,
                detail: self.loop_turn_detail.lock().unwrap().clone(),
            }),
            _ => Err(HostError::new("service_not_found", format!("{service}.{method}"))),
        }
    }

    fn append_session_event(&self, input: Value) -> Result<Value, HostError> {
        let mut events = self.session_events.lock().unwrap();
        let sid = input["session_id"].as_str().unwrap_or_default().to_owned();
        let kind = input["kind"].as_str().unwrap_or_default().to_owned();
        let payload = input.get("payload").cloned().unwrap_or(Value::Null);
        let seq = u64::try_from(
            events
                .iter()
                .filter(|e| e["session_id"].as_str() == Some(sid.as_str()))
                .count(),
        )
        .unwrap_or(0)
            + 1;
        events.push(input);
        Ok(json!({
            "seq": seq,
            "session_id": sid,
            "kind": kind,
            "payload": payload,
            "created_at": 0,
        }))
    }

    fn tools_service(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let sid = input["session_id"].as_str().unwrap_or_default();
        let mode = self
            .session_tool_modes
            .lock()
            .unwrap()
            .get(sid)
            .cloned()
            .unwrap_or_else(|| "all".to_owned());
        match method {
            "list_defs" => {
                if mode == "error" {
                    return Err(HostError::new("storage_error", "tool mode storage unavailable"));
                }
                let tools: Vec<Value> = self
                    .tool_defs
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|t| mode_allows(&mode, t["name"].as_str().unwrap_or_default()))
                    .cloned()
                    .collect();
                Ok(json!({ "tools": tools }))
            }
            "invoke" => {
                if mode == "error" {
                    return Err(HostError::new("storage_error", "tool mode storage unavailable"));
                }
                let tool_name = input["tool_name"].as_str().unwrap_or_default();
                if !mode_allows(&mode, tool_name) {
                    return Ok(json!({
                        "ok": false,
                        "summary": "tool failed",
                        "output": format!("tool '{tool_name}' is disabled in {mode} tool mode"),
                    }));
                }
                Ok(tool_invoke_ok("tools-core", &input))
            }
            other => Err(HostError::new("unknown_method", other)),
        }
    }

    fn accounts_service(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            REGISTER_PROVIDER | UNREGISTER_PLUGIN | ACCOUNT_CLEAR_LIMIT => Ok(Value::Null),
            CLEAR_SESSION_AFFINITY if *self.fail_affinity_clear.lock().unwrap() => {
                Err(HostError::new("storage_error", "could not clear affinity"))
            }
            CLEAR_SESSION_AFFINITY => Ok(Value::Null),
            LIST_ACCOUNTS if *self.fail_accounts_list.lock().unwrap() => {
                Err(HostError::new("storage_error", "could not list accounts"))
            }
            LIST_ACCOUNTS => {
                let req: ListAccountsReq = decode(input).unwrap_or_default();
                let accounts = self
                    .accounts
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|a| req.provider_id.as_deref().is_none_or(|p| a.provider_id == p))
                    .cloned()
                    .collect();
                encode(&ListAccountsRes { accounts })
            }
            UPSERT_ACCOUNT => {
                let req: UpsertAccountReq = decode(input)?;
                let summary = AccountSummary {
                    id: req.id.clone(),
                    provider_id: req.provider_id,
                    label: req.label,
                    identity: req.identity,
                    state: req.state,
                    reason: req.reason,
                    created_at: 1,
                    updated_at: 1,
                };
                self.accounts.lock().unwrap().insert(req.id, summary);
                Ok(Value::Null)
            }
            SET_ACCOUNT_STATE => {
                let req: SetAccountStateReq = decode(input)?;
                if let Some(acct) = self.accounts.lock().unwrap().get_mut(&req.account_id) {
                    acct.state = req.state;
                    acct.reason = req.reason;
                }
                Ok(Value::Null)
            }
            ACQUIRE_ACCOUNT => self.fake_acquire(decode(input)?),
            REPORT_OUTCOME => self.fake_report(decode(input)?),
            other => Err(HostError::new("unknown_method", other)),
        }
    }

    fn fake_acquire(&self, req: AcquireAccountReq) -> Result<Value, HostError> {
        let accounts = self.accounts.lock().unwrap();
        let pref = self.preferred.lock().unwrap().get(&req.provider_id).cloned();
        let chosen = pref
            .and_then(|id| accounts.get(&id))
            .filter(|a| a.provider_id == req.provider_id && a.state == AccountState::Active)
            .or_else(|| {
                accounts
                    .values()
                    .find(|a| a.provider_id == req.provider_id && a.state == AccountState::Active)
            });
        let res = match chosen {
            Some(acct) => AcquireAccountRes::Use {
                account_id: acct.id.clone(),
            },
            None => AcquireAccountRes::Unavailable {
                code: "no_accounts".to_owned(),
                message: format!("no eligible {} account", req.provider_id),
                retry_after_ms: None,
            },
        };
        encode(&res)
    }

    fn fake_report(&self, req: ReportOutcomeReq) -> Result<Value, HostError> {
        match req.outcome {
            AccountOutcome::Success => encode(&ReportOutcomeRes::Ok),
            AccountOutcome::QuotaRefusal { .. } => {
                let has_other = self.accounts.lock().unwrap().values().any(|a| {
                    a.provider_id == req.provider_id
                        && a.id != req.account_id
                        && a.state == AccountState::Active
                });
                if req.continuing && has_other {
                    encode(&ReportOutcomeRes::Switch {
                        from_account_id: req.account_id,
                    })
                } else {
                    encode(&ReportOutcomeRes::Ok)
                }
            }
            AccountOutcome::Quarantine { reason, .. } => {
                if let Some(acct) = self.accounts.lock().unwrap().get_mut(&req.account_id) {
                    acct.state = AccountState::Quarantined;
                    acct.reason = Some(reason);
                }
                encode(&ReportOutcomeRes::Ok)
            }
            _ => encode(&ReportOutcomeRes::Ok),
        }
    }

    fn storage(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let mut kv = self.kv.lock().unwrap();
        match method {
            "kv_get" => {
                let req: KvGetReq = decode(input)?;
                if self.fail_kv_get.lock().unwrap().as_deref() == Some(req.key.as_str()) {
                    return Err(HostError::new(
                        "storage_error",
                        "could not read conversation handle",
                    ));
                }
                encode(&KvGetRes {
                    value: kv.get(&(req.namespace, req.key)).cloned(),
                })
            }
            "kv_put" => {
                let req: KvPutReq = decode(input)?;
                if self.fail_kv_put.lock().unwrap().as_deref() == Some(req.key.as_str())
                    || (self.fail_refusal_write && req.value["outcome"] == "refused_before_prompt")
                {
                    return Err(HostError::new(
                        "storage_error",
                        "could not save provider state",
                    ));
                }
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
}

fn mode_allows(mode: &str, name: &str) -> bool {
    match mode {
        "normal" => name != "code_exec",
        "codemode_only" => name == "code_exec",
        _ => true,
    }
}

fn tool_invoke_ok(source: &str, payload: &Value) -> Value {
    json!({
        "ok": true,
        "summary": source,
        "output": format!("{source}:{}:{}", payload["tool_name"], payload["arguments"]),
    })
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
        if (service, method) == (TOOLS_SERVICE, "invoke")
            && let Some(gate) = &self.tool_invoke_gate
        {
            return Box::pin(async move {
                gate.entered.notify_one();
                gate.release.notified().await;
                self.handle(service, method, input)
            });
        }
        if (service, method) == (STORAGE_SERVICE, "kv_get")
            && input["key"]
                .as_str()
                .is_some_and(|key| key.starts_with("abandoned_native:"))
            && let Some(gate) = self.abandoned_gate.lock().unwrap().clone()
        {
            return Box::pin(async move {
                gate.entered.notify_one();
                gate.release.notified().await;
                self.handle(service, method, input)
            });
        }
        if (service, method) == (SESSION_SERVICE, "append_event")
            && input.get("kind").and_then(Value::as_str) == Some("assistant_message")
            && let Some(gate) = self.flush_gate.lock().unwrap().clone()
        {
            return Box::pin(async move {
                gate.entered.notify_one();
                gate.release.notified().await;
                if *self.fail_flush.lock().unwrap() {
                    return Err(HostError::new(
                        "append_failed",
                        "the session log rejected the message",
                    ));
                }
                self.handle(service, method, input)
            });
        }
        let res = self.handle(service, method, input);
        Box::pin(async move { res })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        self.events
            .lock()
            .unwrap()
            .push((topic.to_owned(), data.clone()));
        if topic == nacho_contracts::topics::AGENT_SYSTEM_PROMPT
            && let Some(prompt) = self.system_prompt.lock().unwrap().clone()
        {
            let sid = data["session_id"].as_str().unwrap_or_default().to_owned();
            return Box::pin(async move {
                Ok(json!({
                    "session_id": sid,
                    "base": prompt,
                    "sections": [],
                }))
            });
        }
        if topic == dyna_session_contracts::TOPIC_BOXED_TOOL_CALL {
            let reply = self
                .boxed_call_reply
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(Ok(data));
            return Box::pin(async move { reply });
        }
        if topic == dyna_session_contracts::TOPIC_TOOL_DECLARATIONS {
            let out = cli_codemode::tool_declarations(self, data);
            return Box::pin(async move { Ok(out) });
        }
        if topic == dyna_session_contracts::TOPIC_ACP_TOOL_ADMISSION {
            let response = cli_codemode::admission_response(self, data);
            return Box::pin(async move { response });
        }
        if topic == TOPIC_AGENT_CLI_MCP_SERVERS {
            let mut out = data;
            if let Some(servers) = self.mcp_server_override.lock().unwrap().clone() {
                out["servers"] = json!(servers);
            }
            let extra = self.extra_mcp_servers.lock().unwrap().clone();
            if let Some(servers) = out.get_mut("servers").and_then(Value::as_array_mut) {
                servers.extend(extra);
            }
            out["exclude_sandbox_tools"] = json!(*self.mcp_exclusions.lock().unwrap());
            return Box::pin(async move { Ok(out) });
        }
        if topic == nacho_contracts::topics::AGENT_PRE_MODEL {
            let mut out = data;
            let extra = self.pre_model_messages.lock().unwrap().clone();
            if let Some(msgs) = out.get_mut("messages").and_then(Value::as_array_mut) {
                msgs.extend(extra.into_iter().map(|message| encode(&message).unwrap()));
            }
            return Box::pin(async move { Ok(out) });
        }
        Box::pin(async { Ok(Value::Null) })
    }

    fn now_secs(&self) -> i64 {
        self.now.load(Ordering::Relaxed)
    }
}

struct FakeVendor {
    id: String,
    mid_turn_steer: bool,
    use_prompt_meta: bool,
    capabilities: Vec<ProviderCapability>,
}

impl FakeVendor {
    fn arc(id: &str, mid_turn_steer: bool) -> Arc<dyn AcpVendor> {
        Arc::new(Self {
            id: id.to_owned(),
            mid_turn_steer,
            use_prompt_meta: true,
            capabilities: vec![ProviderCapability::Preferred],
        })
    }

    fn arc_without_meta(id: &str) -> Arc<dyn AcpVendor> {
        Arc::new(Self {
            id: id.to_owned(),
            mid_turn_steer: false,
            use_prompt_meta: false,
            capabilities: vec![ProviderCapability::Preferred],
        })
    }
}

impl AcpVendor for FakeVendor {
    fn provider(&self) -> AccountProvider {
        AccountProvider {
            id: self.id.clone(),
            name: format!("Fake {}", self.id),
            icon: "terminal".to_owned(),
            service: SERVICE.to_owned(),
            runtime_id: Some(crate::manifest::RUNTIME_ID.to_owned()),
            auth_kind: dyna_accounts_contracts::AuthKind::SignIn,
            capabilities: self.capabilities.clone(),
        }
    }

    fn supports_mid_turn_steer(&self) -> bool {
        self.mid_turn_steer
    }

    fn prepare_launch(&self, _ctx: &LaunchContext<'_>) -> Result<VendorLaunchSpec, HostError> {
        Ok(VendorLaunchSpec {
            program: "fake-acp".to_owned(),
            args: Vec::new(),
            env: Vec::new(),
            clear_env: false,
        })
    }

    fn classify_error(
        &self,
        _account_dir: &Path,
        _acp_session_id: &str,
        error: &HostError,
        _now_secs: i64,
    ) -> TurnErrorKind {
        let raw = error.to_string();
        if raw.contains("QUOTA_RESET:") {
            let ts = raw.split("QUOTA_RESET:").nth(1).and_then(|s| s.parse().ok());
            return TurnErrorKind::UsageLimit {
                reset_at: ts,
                message: raw,
            };
        }
        if raw.contains("RESTRICTED_403") {
            return TurnErrorKind::Restricted {
                message: raw,
            };
        }
        if raw.contains("TRANSIENT_503") {
            return TurnErrorKind::Transient {
                message: raw,
            };
        }
        TurnErrorKind::Other {
            message: raw,
        }
    }

    fn list_models(&self, _account_dir: Option<&Path>) -> Vec<ModelOption> {
        vec![ModelOption {
            id: "fake-model".to_owned(),
            label: Some("Fake Model".to_owned()),
        }]
    }

    fn system_prompt_meta(&self, prompt: &str) -> Option<Value> {
        (self.use_prompt_meta && !prompt.is_empty()).then(|| json!({ "systemPrompt": prompt }))
    }

    fn strip_tool_args(&self, mut args: Value) -> Value {
        if let Some(obj) = args.as_object_mut() {
            obj.remove("toolSummary");
        }
        args
    }

    fn max_tool_result_bytes(&self) -> Option<usize> {
        (self.id == "fake-agy").then_some(9_000)
    }
}

#[derive(Default)]
struct FakeAcpLog {
    methods: Mutex<Vec<String>>,
    requests: Mutex<Vec<(String, Value)>>,
    permission_replies: Mutex<Vec<Value>>,
    permission_reply: tokio::sync::Notify,
    prompt_outcomes: Mutex<VecDeque<Result<Vec<Value>, String>>>,
    new_rpc_error: Option<Value>,
    native_session_ids: Mutex<VecDeque<String>>,
    resume_rpc_error: Option<Value>,
    model_rpc_error: Mutex<Option<Value>>,
    agent_rpc_error: Option<Value>,
    prompt_rpc_error: Option<Value>,
    prompt_stop_reason: Option<&'static str>,
    prompt_delay_ms: Mutex<u64>,
    prompt_gate: Option<Arc<tokio::sync::Notify>>,
    new_gate: Option<Arc<ToolInvokeGate>>,
    ask_permissions: Mutex<Vec<Value>>,
}

impl FakeAcpLog {
    fn params_for(&self, method: &str) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, p)| p.clone())
            .collect()
    }
}

async fn wait_for_method(log: &FakeAcpLog, method: &str) -> bool {
    for _ in 0..50 {
        if log.methods.lock().unwrap().iter().any(|m| m == method) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    false
}

fn fake_acp_factory(log: Arc<FakeAcpLog>) -> ClientFactory {
    Arc::new(move |_transport, _spec, _cwd| {
        let (client_read, server_write) = tokio::io::duplex(65_536);
        let (server_read, client_write) = tokio::io::duplex(65_536);
        let log = Arc::clone(&log);
        tokio::spawn(run_fake_acp(server_read, server_write, log));
        Ok(SessionClient::Acp(AcpClient::from_io(client_read, client_write)))
    })
}

async fn hold_new_session(log: &FakeAcpLog) {
    let Some(gate) = &log.new_gate else {
        return;
    };
    let released = gate.release.notified();
    gate.entered.notify_one();
    released.await;
}

async fn run_fake_acp(
    reader: tokio::io::DuplexStream,
    mut writer: tokio::io::DuplexStream,
    log: Arc<FakeAcpLog>,
) {
    let mut lines = BufReader::new(reader).lines();
    let mut perm_id = 100u64;
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if msg.get("method").is_none() {
            log.permission_replies.lock().unwrap().push(msg);
            log.permission_reply.notify_one();
            continue;
        }
        let method = msg["method"].as_str().unwrap_or_default().to_owned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        log.methods.lock().unwrap().push(method.clone());
        log.requests
            .lock()
            .unwrap()
            .push((method.clone(), params.clone()));
        let id = msg.get("id").cloned();
        match method.as_str() {
            "initialize" => fake_response(&mut writer, id, json!({"ok":true}), None).await,
            "session/new" => {
                hold_new_session(&log).await;
                let native = log.native_session_ids.lock().unwrap().pop_front().unwrap_or_else(|| "acp_1".to_owned());
                fake_response(
                    &mut writer,
                    id,
                    json!({"sessionId":native}),
                    log.new_rpc_error.as_ref(),
                )
                .await
            }
            "session/resume" => {
                fake_response(
                    &mut writer,
                    id,
                    json!({"ok":true}),
                    log.resume_rpc_error.as_ref(),
                )
                .await
            }
            "session/set_config_option" => {
                let error = if params["configId"] == "agent" {
                    log.agent_rpc_error.clone()
                } else {
                    log.model_rpc_error.lock().unwrap().clone()
                };
                fake_response(&mut writer, id, json!({"ok":true}), error.as_ref()).await;
            }
            "session/cancel" => {}
            "session/prompt" => {
                handle_fake_prompt(&mut writer, (id, &params["sessionId"]), &log, &mut perm_id)
                    .await;
            }
            _ => {}
        }
    }
}

async fn fake_response(
    writer: &mut tokio::io::DuplexStream,
    id: Option<Value>,
    result: Value,
    error: Option<&Value>,
) {
    let frame = match error {
        Some(error) => json!({"jsonrpc":"2.0","id":id,"error":error}),
        None => json!({"jsonrpc":"2.0","id":id,"result":result}),
    };
    send_json(writer, frame).await;
}

async fn handle_fake_prompt(
    writer: &mut tokio::io::DuplexStream,
    (id, session_id): (Option<Value>, &Value),
    log: &Arc<FakeAcpLog>,
    perm_id: &mut u64,
) {
    if let Some(gate) = &log.prompt_gate {
        gate.notified().await;
    }
    let delay = *log.prompt_delay_ms.lock().unwrap();
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    let perms: Vec<Value> = log.ask_permissions.lock().unwrap().drain(..).collect();
    for perm in perms {
        *perm_id += 1;
        send_json(
            writer,
            json!({"jsonrpc":"2.0","id":*perm_id,"method":"session/request_permission","params":perm}),
        )
        .await;
    }
    let outcome = log
        .prompt_outcomes
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| Ok(Vec::new()));
    match outcome {
        Ok(updates) => {
            for mut update in updates {
                if update.get("sessionId").is_none() {
                    update["sessionId"] = session_id.clone();
                }
                send_json(
                    writer,
                    json!({"jsonrpc":"2.0","method":"session/update","params":update}),
                )
                .await;
            }
            let stop_reason = log.prompt_stop_reason.unwrap_or("end_turn");
            fake_response(
                writer,
                id,
                json!({"stopReason":stop_reason}),
                log.prompt_rpc_error.as_ref(),
            )
            .await;
        }
        Err(message) => {
            send_json(
                writer,
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":message}}),
            )
            .await;
        }
    }
}

async fn send_json(writer: &mut tokio::io::DuplexStream, value: Value) {
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    let _ = writer.write_all(&bytes).await;
    let _ = writer.flush().await;
}

fn temp_data_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "dyna-agent-cli-test-{tag}-{}",
        crate::host::random_hex(6).unwrap()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

pub(crate) fn test_process_runtime() -> Arc<dyn runtime_process::ProcessRuntime> {
    Arc::new(agent_cli_host::AgentCliHost::new())
}

pub(crate) struct TestSandboxServer {
    pub(crate) addr: std::net::SocketAddr,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

pub(crate) async fn spawn_sandbox_test_server<H: crate::host::Host + 'static>(
    host: Arc<H>,
    registry: Arc<crate::mcp::McpRegistry>,
) -> TestSandboxServer {
    spawn_mcp_test_server(crate::mcp::sandbox_router(move || {
        Some((Arc::clone(&host), Arc::clone(&registry)))
    }))
    .await
}

async fn spawn_mcp_test_server(app: axum::Router) -> TestSandboxServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    TestSandboxServer {
        addr,
        _shutdown: tx,
    }
}

fn test_state(tag: &str, vendors: Vec<Arc<dyn AcpVendor>>, log: Arc<FakeAcpLog>) -> AgentCliState {
    let mut state = AgentCliState::new(temp_data_dir(tag), vendors, test_process_runtime());
    state.cancel_timeout = Duration::from_millis(80);
    state.client_factory = Some(fake_acp_factory(log));
    state
}

async fn seed_account(host: &FakeHost, id: &str, provider: &str, preferred: bool) {
    host.accounts.lock().unwrap().insert(
        id.to_owned(),
        AccountSummary {
            id: id.to_owned(),
            provider_id: provider.to_owned(),
            label: format!("Account {id}"),
            identity: format!("{id}@example.test"),
            state: AccountState::Active,
            reason: None,
            created_at: 1,
            updated_at: 1,
        },
    );
    if preferred {
        host.preferred
            .lock()
            .unwrap()
            .insert(provider.to_owned(), id.to_owned());
    }
}
