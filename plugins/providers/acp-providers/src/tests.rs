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
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::acp::AcpClient;
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::{
    ACCOUNTS_SERVICE, LINK_SERVICE, PODMAN_SERVICE, PROFILES_SERVICE, ROOMS_SERVICE,
    RUNTIMES_SERVICE, SERVICE, SESSION_SERVICE, STORAGE_SERVICE, TOOLS_SERVICE,
};
use crate::turn::{AgentCliState, ClientFactory};
use crate::vendor::{AcpVendor, TurnErrorKind, VendorLaunchSpec};

mod acp_and_turn;
mod agy;
mod attachments;
mod installer;
mod mcp_and_accounts;
mod vibe;

struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    accounts: Mutex<BTreeMap<String, AccountSummary>>,
    preferred: Mutex<BTreeMap<String, String>>,
    calls: Mutex<Vec<(String, String, Value)>>,
    events: Mutex<Vec<(String, Value)>>,
    session_events: Mutex<Vec<Value>>,
    profiles: Mutex<BTreeMap<String, (String, String)>>,
    session_hosts: Mutex<BTreeMap<String, (String, String)>>,
    system_prompt: Mutex<Option<String>>,
    link_url: Mutex<String>,
    now: AtomicI64,
}

impl FakeHost {
    fn new() -> Self {
        Self {
            kv: Mutex::new(BTreeMap::new()),
            accounts: Mutex::new(BTreeMap::new()),
            preferred: Mutex::new(BTreeMap::new()),
            calls: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
            session_events: Mutex::new(Vec::new()),
            profiles: Mutex::new(BTreeMap::new()),
            session_hosts: Mutex::new(BTreeMap::new()),
            system_prompt: Mutex::new(None),
            link_url: Mutex::new("http://127.0.0.1:9999".to_owned()),
            now: AtomicI64::new(1_700_000_000),
        }
    }

    fn set_system_prompt(&self, text: &str) {
        *self.system_prompt.lock().unwrap() = Some(text.to_owned());
    }

    fn set_profile(&self, name: &str, provider: &str, model: &str) {
        self.profiles
            .lock()
            .unwrap()
            .insert(name.to_owned(), (provider.to_owned(), model.to_owned()));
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
            (SESSION_SERVICE, "append_event") => {
                self.session_events.lock().unwrap().push(input);
                Ok(Value::Null)
            }
            (PROFILES_SERVICE, "get") => self.get_profile(&input),
            (ROOMS_SERVICE, "get_session") => Ok(self.get_session(&input)),
            (LINK_SERVICE, "mint_token") => Ok(json!({
                "token": "link_tok_test",
                "url": self.link_url.lock().unwrap().clone(),
            })),
            (PODMAN_SERVICE, "box_ensure") => Ok(json!({
                "session_id": input["session_id"],
                "host_id": "box-1",
                "ready": true,
            })),
            (PODMAN_SERVICE, "box_call_service") => self.box_call_service(&input),
            (TOOLS_SERVICE, "list_defs") => Ok(host_tool_defs()),
            (TOOLS_SERVICE, "invoke") => Ok(tool_invoke_ok("host", &input)),
            (RUNTIMES_SERVICE, _) => Ok(Value::Null),
            (ACCOUNTS_SERVICE, _) => self.accounts_service(method, input),
            _ => Err(HostError::new("service_not_found", format!("{service}.{method}"))),
        }
    }

    fn accounts_service(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            REGISTER_PROVIDER | UNREGISTER_PLUGIN | ACCOUNT_CLEAR_LIMIT
            | CLEAR_SESSION_AFFINITY => Ok(Value::Null),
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

    fn get_profile(&self, input: &Value) -> Result<Value, HostError> {
        let name = input["name"].as_str().unwrap_or_default();
        let Some((provider, model)) = self.profiles.lock().unwrap().get(name).cloned() else {
            return Err(HostError::new("profile_not_found", name));
        };
        Ok(json!({ "profile": { "name": name, "provider": provider, "model": model } }))
    }

    fn get_session(&self, input: &Value) -> Value {
        let sid = input["session_id"].as_str().unwrap_or_default();
        let (room_id, host) = self
            .session_hosts
            .lock()
            .unwrap()
            .get(sid)
            .cloned()
            .unwrap_or_else(|| ("room_1".to_owned(), String::new()));
        json!({ "id": sid, "room_id": room_id, "host": host })
    }

    fn box_call_service(&self, input: &Value) -> Result<Value, HostError> {
        match input["method"].as_str().unwrap_or_default() {
            "list_defs" => Ok(box_tool_defs()),
            "invoke" => Ok(tool_invoke_ok("box", &input["payload"])),
            other => Err(HostError::new("unknown_method", other)),
        }
    }
}

fn box_tool_defs() -> Value {
    json!({
        "tools": [
            { "name": "read_file", "description": "read", "parameters": { "type": "object" } },
            { "name": "post", "description": "dup from link-client", "parameters": { "type": "object" } }
        ]
    })
}

fn host_tool_defs() -> Value {
    json!({
        "tools": [
            { "name": "read_file", "description": "host read", "parameters": { "type": "object" } }
        ]
    })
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
}

impl FakeVendor {
    fn arc(id: &str, mid_turn_steer: bool) -> Arc<dyn AcpVendor> {
        Arc::new(Self {
            id: id.to_owned(),
            mid_turn_steer,
            use_prompt_meta: true,
        })
    }

    fn arc_without_meta(id: &str) -> Arc<dyn AcpVendor> {
        Arc::new(Self {
            id: id.to_owned(),
            mid_turn_steer: false,
            use_prompt_meta: false,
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
            capabilities: vec![ProviderCapability::Preferred],
        }
    }

    fn supports_mid_turn_steer(&self) -> bool {
        self.mid_turn_steer
    }

    fn prepare_launch(
        &self,
        _account_dir: &Path,
        _session_cwd: &Path,
        _session_id: &str,
        _system_prompt: &str,
    ) -> Result<VendorLaunchSpec, HostError> {
        Ok(VendorLaunchSpec {
            program: "fake-acp".to_owned(),
            args: Vec::new(),
            env: Vec::new(),
            clear_env: false,
        })
    }

    fn classify_error(&self, _acct: &Path, _acp_sid: &str, raw: &str) -> TurnErrorKind {
        if raw.contains("QUOTA_RESET:") {
            let ts = raw.split("QUOTA_RESET:").nth(1).and_then(|s| s.parse().ok());
            return TurnErrorKind::UsageLimit {
                reset_at: ts,
                message: raw.to_owned(),
            };
        }
        if raw.contains("RESTRICTED_403") {
            return TurnErrorKind::Restricted {
                message: raw.to_owned(),
            };
        }
        if raw.contains("TRANSIENT_503") {
            return TurnErrorKind::Transient {
                message: raw.to_owned(),
            };
        }
        TurnErrorKind::Other {
            message: raw.to_owned(),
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
}

#[derive(Default)]
struct FakeAcpLog {
    methods: Mutex<Vec<String>>,
    requests: Mutex<Vec<(String, Value)>>,
    permission_replies: Mutex<Vec<Value>>,
    prompt_outcomes: Mutex<VecDeque<Result<Vec<Value>, String>>>,
    prompt_delay_ms: Mutex<u64>,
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
    Arc::new(move |_spec, _cwd| {
        let (client_read, server_write) = tokio::io::duplex(65_536);
        let (server_read, client_write) = tokio::io::duplex(65_536);
        let log = Arc::clone(&log);
        tokio::spawn(run_fake_acp(server_read, server_write, log));
        Ok(AcpClient::from_io(client_read, client_write))
    })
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
            continue;
        }
        let method = msg["method"].as_str().unwrap_or_default().to_owned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        log.methods.lock().unwrap().push(method.clone());
        log.requests.lock().unwrap().push((method.clone(), params));
        let id = msg.get("id").cloned();
        match method.as_str() {
            "initialize" => send_json(&mut writer, json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}})).await,
            "session/new" => send_json(&mut writer, json!({"jsonrpc":"2.0","id":id,"result":{"sessionId":"acp_1"}})).await,
            "session/resume" => send_json(&mut writer, json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}})).await,
            "session/set_config_option" => send_json(&mut writer, json!({"jsonrpc":"2.0","id":id,"result":{"ok":true}})).await,
            "session/cancel" => {}
            "session/prompt" => {
                handle_fake_prompt(&mut writer, id, &log, &mut perm_id).await;
            }
            _ => {}
        }
    }
}

async fn handle_fake_prompt(
    writer: &mut tokio::io::DuplexStream,
    id: Option<Value>,
    log: &Arc<FakeAcpLog>,
    perm_id: &mut u64,
) {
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
            for update in updates {
                send_json(
                    writer,
                    json!({"jsonrpc":"2.0","method":"session/update","params":update}),
                )
                .await;
            }
            send_json(writer, json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":"end_turn"}})).await;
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

fn test_state(tag: &str, vendors: Vec<Arc<dyn AcpVendor>>, log: Arc<FakeAcpLog>) -> AgentCliState {
    let mut state = AgentCliState::new(temp_data_dir(tag), vendors);
    state.retry_delays = [Duration::from_millis(1), Duration::from_millis(1)];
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
