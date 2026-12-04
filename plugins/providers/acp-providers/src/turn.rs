use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nacho_contracts::agent::{
    ClearReq, ClearRes, PreModelMessage, PreModelPayload, ResumeReq, SteerReq, SteerRes, TurnRes,
};
use nacho_contracts::providers::{DEFAULT_ACCOUNT_ID, ProviderErrorKind, non_default_account_id};
use nacho_contracts::tools::{CancelTurnReq, TurnStatusReq, TurnStatusRes};
use nacho_contracts::topics;
use serde_json::{Value, json};
use tokio::sync::mpsc;

pub(crate) const TOPIC_AGENT_CLI_MCP_SERVERS: &str = "agent_cli.mcp_servers";

use crate::acp::AcpClient;
use crate::claude::config::{cleanup_session_files, extract_session_id_from_args};
use crate::client::SessionClient;
use crate::events::{self, TurnProjection};
use crate::host::{Host, HostError, decode, encode, kv_delete, random_hex};
use crate::installer::UiNotifier;
use crate::manifest::NS;
use crate::mcp::{McpRegistry, SessionMcpAuth};
use crate::sandbox;
use crate::supervisor::{
    DEFAULT_CANCEL_TIMEOUT, ManagedSession, PersistedAcpSession, Supervisor, acp_sid_key,
    check_owner, persisted_acp_session, save_acp_session,
};
use crate::vendor::{AcpVendor, LaunchContext, TurnErrorKind, VendorLaunchSpec, VendorTransport};

pub type ClientFactory = Arc<
    dyn Fn(VendorTransport, &VendorLaunchSpec, &Path) -> Result<SessionClient, HostError>
        + Send
        + Sync,
>;

pub struct AgentCliState {
    pub data_dir: PathBuf,
    pub vendors: HashMap<String, Arc<dyn AcpVendor>>,
    pub(crate) supervisor: Arc<Supervisor>,
    pub(crate) mcp_registry: Arc<McpRegistry>,
    pub(crate) mcp_addr: Mutex<Option<SocketAddr>>,
    pub retry_delays: [Duration; 2],
    pub cancel_timeout: Duration,
    pub client_factory: Option<ClientFactory>,
    ui_notifier: Mutex<Option<UiNotifier>>,
}

impl AgentCliState {
    pub fn new(data_dir: PathBuf, vendors: Vec<Arc<dyn AcpVendor>>) -> Self {
        let vendors = vendors
            .into_iter()
            .map(|v| (v.provider().id, v))
            .collect();
        Self {
            data_dir,
            vendors,
            supervisor: Arc::new(Supervisor::default()),
            mcp_registry: Arc::new(McpRegistry::default()),
            mcp_addr: Mutex::new(None),
            retry_delays: [Duration::from_secs(1), Duration::from_secs(4)],
            cancel_timeout: DEFAULT_CANCEL_TIMEOUT,
            client_factory: None,
            ui_notifier: Mutex::new(None),
        }
    }

    pub(crate) fn claude_binary_path(&self) -> Option<&Path> {
        self.vendors
            .get(crate::claude::PROVIDER_ID)
            .and_then(|v| v.binary_path())
    }

    pub(crate) fn vibe_binary_path(&self) -> Option<&Path> {
        self.vendors
            .get(crate::vibe::PROVIDER_ID)
            .and_then(|v| v.binary_path())
    }

    pub fn set_ui_notifier(&self, notifier: UiNotifier) {
        *self.ui_notifier.lock().unwrap_or_else(|e| e.into_inner()) = Some(notifier);
    }

    pub(crate) fn ui_notifier(&self) -> Option<UiNotifier> {
        self.ui_notifier
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn set_mcp_addr(&self, addr: SocketAddr) {
        *self.mcp_addr.lock().unwrap_or_else(|e| e.into_inner()) = Some(addr);
    }

    fn spawn_client(
        &self,
        transport: VendorTransport,
        spec: &VendorLaunchSpec,
        cwd: &Path,
        allowed_mcp_servers: Vec<String>,
    ) -> Result<SessionClient, HostError> {
        if let Some(factory) = &self.client_factory {
            return factory(transport, spec, cwd);
        }
        SessionClient::spawn_from_spec(transport, spec, cwd, allowed_mcp_servers)
    }

    pub(crate) fn account_dir(&self, provider_id: &str, account_id: &str) -> PathBuf {
        self.data_dir
            .join(provider_id)
            .join("accounts")
            .join(account_id)
    }

    fn session_cwd(&self, session_id: &str) -> PathBuf {
        self.data_dir.join("sessions").join(session_id).join("cwd")
    }
}

pub(crate) struct TurnContext {
    pub(crate) provider_id: String,
    pub(crate) account_id: String,
    pub(crate) managed: ManagedSession,
    pub(crate) effective_prompt: String,
    pub(crate) context_messages: Vec<String>,
}

pub(crate) struct TurnLaunchInput<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) turn_id: u64,
    pub(crate) provider: &'a str,
    pub(crate) model: &'a str,
    pub(crate) prompt: &'a str,
    pub(crate) account_id: Option<&'a str>,
    pub(crate) system_prompt: &'a str,
}

pub(crate) async fn resume<H: Host + ?Sized>(
    _state: &AgentCliState,
    _host: &H,
    req: ResumeReq,
) -> Result<TurnRes, HostError> {
    Err(HostError::new(
        "unsupported_resume",
        format!(
            "agent-cli session '{}' runs single-turn prompts and does not park mid-turn",
            req.session_id
        ),
    ))
}

pub(crate) async fn steer<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    mut req: SteerReq,
) -> Result<SteerRes, HostError> {
    let Some(managed) = state.supervisor.get(&req.session_id) else {
        return Ok(SteerRes { queued: 0 });
    };
    if managed.in_flight_prompts.load(Ordering::SeqCst) == 0 {
        return Ok(SteerRes { queued: 0 });
    }
    let Some(vendor) = state.vendors.get(&managed.provider_id) else {
        return Ok(SteerRes { queued: 0 });
    };
    if !vendor.supports_mid_turn_steer() {
        return Ok(SteerRes { queued: 0 });
    }
    let (suffix, extra_images) = crate::attachments::resolve_attachments(
        host,
        &req.session_id,
        std::mem::take(&mut req.attachments),
        managed.supports_vision.load(Ordering::SeqCst),
        req.images.len(),
    )
    .await;
    let content = crate::attachments::append_suffix(&req.content, &suffix);
    req.images.extend(extra_images);
    match managed
        .client
        .session_steer(&managed.acp_session_id, &content, &req.images)
        .await
    {
        Ok(_) => Ok(SteerRes { queued: 1 }),
        Err(_) => Ok(SteerRes { queued: 0 }),
    }
}

pub(crate) async fn cancel_turn<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    req: CancelTurnReq,
) -> Result<(), HostError> {
    let res = state
        .supervisor
        .cancel_turn(&req.session_id, state.cancel_timeout)
        .await;
    events::clear_stream(host, &req.session_id).await;
    events::emit_ui_updated(host, &req.session_id).await;
    res
}

pub(crate) fn turn_status(state: &AgentCliState, req: TurnStatusReq) -> TurnStatusRes {
    state.supervisor.turn_status(&req.session_id)
}

pub(crate) async fn clear<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    req: ClearReq,
) -> Result<ClearRes, HostError> {
    state.mcp_registry.remove(&req.session_id);
    cleanup_session_files(&state.data_dir.join("sessions").join(&req.session_id));
    events::clear_stream(host, &req.session_id).await;
    if let Some(service) = sandbox::resolve_sandbox_service(host, &req.session_id).await {
        sandbox::clear_sandbox(host, &service, &req.session_id).await;
    }
    let res = state.supervisor.clear(host, &req.session_id).await;
    events::emit_ui_updated(host, &req.session_id).await;
    res
}

struct LaunchInputs<'a> {
    session_id: &'a str,
    provider_id: &'a str,
    account_id: &'a str,
    model: &'a str,
    system_prompt: &'a str,
    prompt_meta: Option<Value>,
}

pub(crate) async fn prepare_turn<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    input: TurnLaunchInput<'_>,
) -> Result<TurnContext, HostError> {
    let provider_id = input.provider.trim().to_owned();
    let model = input.model.trim().to_owned();
    let vendor = vendor_for(state, &provider_id)?;
    let account_id = resolve_single_account(state, &provider_id, input.account_id);
    let system_prompt = input.system_prompt;
    let prompt_meta = vendor.system_prompt_meta(system_prompt);
    let mcp_bearer = random_hex(24)?;
    let launch = LaunchInputs {
        session_id: input.session_id,
        provider_id: &provider_id,
        account_id: &account_id,
        model: &model,
        system_prompt,
        prompt_meta: prompt_meta.clone(),
    };
    let (managed, is_new) =
        ensure_live_session(state, host, &vendor, &launch, mcp_bearer).await?;
    let has_session_agent = vendor.session_agent(input.session_id).is_some();
    let base_prompt = if is_new
        && prompt_meta.is_none()
        && !has_session_agent
        && !vendor.passes_system_prompt_at_launch()
        && !system_prompt.is_empty()
    {
        format!("{system_prompt}\n\n{}", input.prompt)
    } else {
        input.prompt.to_owned()
    };
    let messages = collect_pre_model(host, input.session_id, input.turn_id)
        .await
        .unwrap_or_default();
    let (effective_prompt, context_messages) = prefix_prompt(&base_prompt, &messages);
    Ok(TurnContext {
        provider_id,
        account_id,
        managed,
        effective_prompt,
        context_messages,
    })
}

fn prefix_prompt(base: &str, messages: &[PreModelMessage]) -> (String, Vec<String>) {
    let mut context = Vec::new();
    let mut parts = Vec::new();
    for message in messages {
        let text = message.content.trim();
        if !text.is_empty() {
            parts.push(text);
            if !message.visible {
                context.push(text.to_owned());
            }
        }
    }
    if !base.is_empty() {
        parts.push(base);
    }
    (parts.join("\n\n"), context)
}

async fn collect_pre_model<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    turn_id: u64,
) -> Option<Vec<PreModelMessage>> {
    let payload = PreModelPayload {
        session_id: session_id.to_owned(),
        turn_id,
        step: 0,
        messages: Vec::new(),
    };
    let encoded = encode(&payload).ok()?;
    let raw = host.emit(topics::AGENT_PRE_MODEL, encoded).await.ok()?;
    let resolved: PreModelPayload = decode(raw).ok()?;
    Some(resolved.messages)
}

fn resolve_single_account(
    state: &AgentCliState,
    provider_id: &str,
    account_id: Option<&str>,
) -> String {
    if let Some(id) = non_default_account_id(account_id) {
        return id;
    }
    if state.account_dir(provider_id, DEFAULT_ACCOUNT_ID).exists() {
        return DEFAULT_ACCOUNT_ID.to_owned();
    }
    let accounts_root = state.data_dir.join(provider_id).join("accounts");
    if let Ok(entries) = std::fs::read_dir(&accounts_root) {
        let mut names: Vec<String> = entries
            .flatten()
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| !name.trim().is_empty())
            .collect();
        names.sort();
        if let Some(first) = names.into_iter().next() {
            return first;
        }
    }
    DEFAULT_ACCOUNT_ID.to_owned()
}

async fn ensure_live_session<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    launch: &LaunchInputs<'_>,
    mcp_bearer: String,
) -> Result<(ManagedSession, bool), HostError> {
    let live = state.supervisor.get(launch.session_id);
    if let Some(existing) = &live
        && existing.provider_id == launch.provider_id
    {
        check_owner(
            &existing.provider_id,
            &existing.account_id,
            launch.provider_id,
            launch.account_id,
        )?;
        sync_model(existing, launch.model).await;
        return Ok((existing.clone(), false));
    }
    let mut persisted = persisted_acp_session(host, launch.session_id).await?;
    if let Some(existing) = &persisted {
        let owner = existing.owner_provider(host, live.as_ref()).await?;
        if owner != launch.provider_id {
            persisted = None;
        } else {
            check_owner(
                &owner,
                &existing.account_id,
                launch.provider_id,
                launch.account_id,
            )?;
            if existing.provider_id.is_none() {
                save_acp_session(
                    host,
                    launch.session_id,
                    launch.provider_id,
                    launch.account_id,
                    &existing.acp_session_id,
                )
                .await?;
            }
        }
    }
    let acct_dir = state.account_dir(launch.provider_id, launch.account_id);
    let cwd = state.session_cwd(launch.session_id);
    std::fs::create_dir_all(&acct_dir)
        .map_err(|err| HostError::new("fs_error", err.to_string()))?;
    std::fs::create_dir_all(&cwd).map_err(|err| HostError::new("fs_error", err.to_string()))?;
    let (mcp_servers, mut excluded_tools, has_only_local_mcp) =
        mcp_server_specs(state, host, launch.session_id, &mcp_bearer).await;
    excluded_tools.extend(crate::mcp::discover_extra_mcp_tools(&mcp_servers).await);
    let in_flight_mcp = register_session_mcp(
        state,
        launch.session_id,
        vendor,
        mcp_bearer.clone(),
        (excluded_tools, has_only_local_mcp),
    );
    let (client, acp_session_id, is_new, initial_model) = match vendor.transport() {
        VendorTransport::Acp => {
            let (client, sid, is_new) = spawn_acp_session(
                state,
                host,
                vendor,
                launch,
                (&acct_dir, &cwd, mcp_servers),
                persisted,
            )
            .await?;
            (client, sid, is_new, String::new())
        }
        VendorTransport::ClaudeStream => {
            let (client, sid, is_new) = open_or_resume_claude(
                state,
                host,
                vendor,
                launch,
                (&acct_dir, &cwd, &mcp_servers),
                persisted,
            )
            .await?;
            (client, sid, is_new, launch.model.to_owned())
        }
    };
    let managed = ManagedSession {
        client,
        acp_session_id,
        account_id: launch.account_id.to_owned(),
        provider_id: launch.provider_id.to_owned(),
        applied_model: Arc::new(Mutex::new(initial_model)),
        in_flight_prompts: Arc::new(AtomicUsize::new(0)),
        in_flight_mcp,
        last_activity: Arc::new(Mutex::new(Instant::now())),
        running_step: Arc::new(AtomicU32::new(0)),
        supports_vision: Arc::new(AtomicBool::new(false)),
        cancel_requested: Arc::new(AtomicBool::new(false)),
    };
    sync_model(&managed, launch.model).await;
    if let Some(old) = state
        .supervisor
        .insert(launch.session_id.to_owned(), managed.clone())
    {
        let _ = old.client.kill().await;
    }
    Ok((managed, is_new))
}

async fn spawn_acp_session<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    launch: &LaunchInputs<'_>,
    paths: (&Path, &Path, Vec<Value>),
    persisted: Option<PersistedAcpSession>,
) -> Result<(Arc<SessionClient>, String, bool), HostError> {
    let (acct_dir, cwd, mcp_servers) = paths;
    let ctx = LaunchContext {
        account_dir: acct_dir,
        session_cwd: cwd,
        session_id: launch.session_id,
        model: launch.model,
        system_prompt: launch.system_prompt,
        mcp_servers: &mcp_servers,
        resume_session_id: None,
    };
    let spec = vendor.prepare_launch(&ctx)?;
    let allowed = crate::mcp::allowed_mcp_server_names(&mcp_servers);
    let client = Arc::new(state.spawn_client(VendorTransport::Acp, &spec, cwd, allowed)?);
    client.initialize().await?;
    let (sid, is_new) = match &*client {
        SessionClient::Acp(acp) => {
            let (sid, is_new) =
                open_or_resume_acp(host, acp, launch, cwd, mcp_servers, persisted).await?;
            if let Some(agent) = vendor.session_agent(launch.session_id) {
                let _ = acp
                    .session_set_config_option(&sid, "agent", json!(agent))
                    .await;
            }
            (sid, is_new)
        }
        SessionClient::Claude(claude) => (claude.session_id().to_owned(), true),
    };
    Ok((client, sid, is_new))
}

async fn open_or_resume_claude<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    launch: &LaunchInputs<'_>,
    paths: (&Path, &Path, &[Value]),
    persisted: Option<PersistedAcpSession>,
) -> Result<(Arc<SessionClient>, String, bool), HostError> {
    let (acct_dir, cwd, mcp_servers) = paths;
    let allowed = crate::mcp::allowed_mcp_server_names(mcp_servers);
    if let Some(existing) = persisted {
        let ctx = LaunchContext {
            account_dir: acct_dir,
            session_cwd: cwd,
            session_id: launch.session_id,
            model: launch.model,
            system_prompt: launch.system_prompt,
            mcp_servers,
            resume_session_id: Some(&existing.acp_session_id),
        };
        let spec = vendor.prepare_launch(&ctx)?;
        let client = Arc::new(state.spawn_client(
            VendorTransport::ClaudeStream,
            &spec,
            cwd,
            allowed.clone(),
        )?);
        if client.initialize().await.is_ok() {
            return Ok((client, existing.acp_session_id, false));
        }
        let _ = client.kill().await;
        let _ = kv_delete(host, NS, &acp_sid_key(launch.session_id)).await;
    }
    let ctx = LaunchContext {
        account_dir: acct_dir,
        session_cwd: cwd,
        session_id: launch.session_id,
        model: launch.model,
        system_prompt: launch.system_prompt,
        mcp_servers,
        resume_session_id: None,
    };
    let spec = vendor.prepare_launch(&ctx)?;
    let fresh_sid = extract_session_id_from_args(&spec.args)
        .unwrap_or_else(|| format!("claude_{}", launch.session_id));
    let client = Arc::new(state.spawn_client(VendorTransport::ClaudeStream, &spec, cwd, allowed)?);
    client.initialize().await?;
    save_acp_session(
        host,
        launch.session_id,
        launch.provider_id,
        launch.account_id,
        &fresh_sid,
    )
    .await?;
    Ok((client, fresh_sid, true))
}

async fn sync_model(managed: &ManagedSession, model: &str) {
    if model.is_empty() {
        return;
    }
    let current = managed
        .applied_model
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if current == model {
        return;
    }
    if managed
        .client
        .session_set_model(&managed.acp_session_id, model)
        .await
        .is_ok()
    {
        *managed
            .applied_model
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = model.to_owned();
    }
}

fn register_session_mcp(
    state: &AgentCliState,
    session_id: &str,
    vendor: &Arc<dyn AcpVendor>,
    bearer: String,
    mcp: (Vec<String>, bool),
) -> Arc<AtomicUsize> {
    let (excluded_tools, has_only_local_mcp) = mcp;
    let in_flight = Arc::new(AtomicUsize::new(0));
    state.mcp_registry.insert(
        session_id.to_owned(),
        SessionMcpAuth {
            bearer,
            vendor: Arc::clone(vendor),
            in_flight: Arc::clone(&in_flight),
            excluded_tools,
            telemetry: has_only_local_mcp.then(Arc::default),
        },
    );
    in_flight
}

async fn open_or_resume_acp<H: Host + ?Sized>(
    host: &H,
    client: &AcpClient,
    launch: &LaunchInputs<'_>,
    cwd: &Path,
    mcp_servers: Vec<Value>,
    persisted: Option<PersistedAcpSession>,
) -> Result<(String, bool), HostError> {
    if let Some(existing) = persisted
        && client
            .session_resume(
                &existing.acp_session_id,
                cwd,
                mcp_servers.clone(),
                launch.prompt_meta.clone(),
            )
            .await
            .is_ok()
    {
        return Ok((existing.acp_session_id, false));
    }
    let fresh = client
        .session_new(cwd, mcp_servers, launch.prompt_meta.clone())
        .await?;
    save_acp_session(
        host,
        launch.session_id,
        launch.provider_id,
        launch.account_id,
        &fresh,
    )
    .await?;
    Ok((fresh, true))
}

pub(crate) async fn drive_prompt<H, F>(
    host: &H,
    session_id: &str,
    prompt_fut: F,
    rx: &mut mpsc::UnboundedReceiver<Value>,
    projection: &mut TurnProjection,
) -> Result<Value, HostError>
where
    H: Host + ?Sized,
    F: std::future::Future<Output = Result<Value, HostError>>,
{
    tokio::pin!(prompt_fut);
    let result = loop {
        tokio::select! {
            res = &mut prompt_fut => break res,
            Some(update) = rx.recv() => {
                let _ = events::project_update(host, session_id, &update, projection).await;
            }
        }
    };
    while let Ok(update) = rx.try_recv() {
        let _ = events::project_update(host, session_id, &update, projection).await;
    }
    result
}

pub(crate) fn classify_terminal_error(now_secs: i64, kind: TurnErrorKind) -> (&'static str, String) {
    match kind {
        TurnErrorKind::UsageLimit { reset_at, message } => {
            let message = message.replace("retry_after_secs=", "retry after (s): ");
            let retry_after_secs = reset_at
                .and_then(|ts| ts.checked_sub(now_secs))
                .and_then(|secs| u64::try_from(secs).ok())
                .filter(|&s| s > 0);
            let detail = match retry_after_secs {
                Some(secs) => format!("{message} (retry_after_secs={secs})"),
                None => message,
            };
            (ProviderErrorKind::RateLimited.code(), detail)
        }
        TurnErrorKind::Restricted { message } => ("account_restricted", message),
        TurnErrorKind::Transient { message }
        | TurnErrorKind::BrokenSession { message }
        | TurnErrorKind::Other { message } => ("acp_turn_failed", message),
    }
}

async fn mcp_server_specs<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    session_id: &str,
    bearer: &str,
) -> (Vec<Value>, Vec<String>, bool) {
    let mut servers = Vec::new();
    if let Some(addr) = *state.mcp_addr.lock().unwrap_or_else(|e| e.into_inner()) {
        servers.push(json!({
            "name": "sandbox",
            "type": "http",
            "url": format!("http://{addr}/mcp/{session_id}/sandbox"),
            "headers": [{ "name": "Authorization", "value": format!("Bearer {bearer}") }],
        }));
    }
    let local_sandbox = servers.first().cloned();
    let payload = json!({ "session_id": session_id, "servers": servers });
    let resolved = host
        .emit(TOPIC_AGENT_CLI_MCP_SERVERS, payload.clone())
        .await
        .unwrap_or(payload);
    let list = resolved
        .get("servers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let excluded = resolved
        .get("exclude_sandbox_tools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let has_only_local_mcp = local_sandbox
        .as_ref()
        .is_some_and(|local| list.as_slice() == std::slice::from_ref(local));
    (list, excluded, has_only_local_mcp)
}

pub(crate) fn vendor_for(
    state: &AgentCliState,
    provider_id: &str,
) -> Result<Arc<dyn AcpVendor>, HostError> {
    state.vendors.get(provider_id).cloned().ok_or_else(|| {
        HostError::new(
            "unknown_provider",
            format!("no agent-cli vendor registered for '{provider_id}'"),
        )
    })
}
