use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dyna_accounts_contracts::{
    ACQUIRE_ACCOUNT, AccountOutcome, AcquireAccountReq, AcquireAccountRes, REPORT_OUTCOME,
    ReportOutcomeReq, ReportOutcomeRes,
};
use nacho_contracts::agent::{
    ClearReq, ClearRes, ResumeReq, RunTurnReq, SteerReq, SteerRes, SystemPromptPayload, TurnRes,
};
use nacho_contracts::llm::ImageAttachment;
use nacho_contracts::tools::{CancelTurnReq, TurnStatusReq, TurnStatusRes};
use nacho_contracts::topics;
use sandbox_contracts::TOPIC_AGENT_CLI_MCP_SERVERS;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::acp::{AcpClient, PromptInput};
use crate::claude::config::{cleanup_session_files, extract_session_id_from_args};
use crate::client::SessionClient;
use crate::events::{self, TurnProjection};
use crate::host::{Host, HostError, call_json, decode, encode, kv_delete, random_hex};
use crate::installer::UiNotifier;
use crate::manifest::{ACCOUNTS_SERVICE, NS};
use crate::mcp::{McpRegistry, SessionMcpAuth};
use crate::sandbox;
use crate::supervisor::{
    DEFAULT_CANCEL_TIMEOUT, ManagedSession, Supervisor, acp_sid_key, persisted_acp_session,
    save_acp_session,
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
    turn_counter: AtomicU32,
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
            turn_counter: AtomicU32::new(1),
        }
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
    pub(crate) model: String,
    pub(crate) account_id: String,
    pub(crate) managed: ManagedSession,
    pub(crate) effective_prompt: String,
}

pub(crate) struct TurnLaunchInput<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) provider: &'a str,
    pub(crate) model: &'a str,
    pub(crate) prompt: &'a str,
    pub(crate) account_id: Option<&'a str>,
    pub(crate) system_prompt: Option<&'a str>,
}

pub(crate) async fn run_turn<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    mut req: RunTurnReq,
) -> Result<TurnRes, HostError> {
    let input = TurnLaunchInput {
        session_id: &req.session_id,
        provider: &req.model_config.provider,
        model: &req.model_config.model,
        prompt: &req.prompt,
        account_id: None,
        system_prompt: None,
    };
    let ctx = prepare_turn(state, host, input).await?;
    let vendor = vendor_for(state, &ctx.provider_id)?;
    let supports_vision = req.supports_vision.unwrap_or(false);
    ctx.managed
        .supports_vision
        .store(supports_vision, Ordering::SeqCst);
    let (suffix, extra_images) = crate::attachments::resolve_attachments(
        host,
        &req.session_id,
        std::mem::take(&mut req.attachments),
        supports_vision,
        req.images.len(),
    )
    .await;
    let user_prompt = crate::attachments::append_suffix(&req.prompt, &suffix);
    let prompt = crate::attachments::append_suffix(&ctx.effective_prompt, &suffix);
    req.images.extend(extra_images);
    events::append_user_message(host, &req.session_id, &user_prompt, &req.images).await?;
    let turn_id = u64::from(state.turn_counter.fetch_add(1, Ordering::Relaxed));
    execute_prompt_with_retries(
        state,
        host,
        &vendor,
        &ctx,
        (&req.session_id, &prompt, &req.images, turn_id),
    )
    .await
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
    let sandbox_service = sandbox::resolve_sandbox_service(host, input.session_id).await;
    let account_id = match input.account_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => id.to_owned(),
        None => {
            let continuing = state.supervisor.get(input.session_id).is_some()
                || persisted_acp_session(host, input.session_id)
                    .await?
                    .is_some();
            acquire_or_switch_account(host, &provider_id, &model, input.session_id, continuing)
                .await?
        }
    };
    let system_prompt = match input.system_prompt {
        Some(prompt) => prompt.to_owned(),
        None => compose_system_prompt(host, input.session_id).await,
    };
    let prompt_meta = vendor.system_prompt_meta(&system_prompt);
    let mcp_bearer = random_hex(24)?;
    let launch = LaunchInputs {
        session_id: input.session_id,
        provider_id: &provider_id,
        account_id: &account_id,
        model: &model,
        system_prompt: &system_prompt,
        prompt_meta: prompt_meta.clone(),
    };
    let (managed, is_new) = ensure_live_session(
        state,
        host,
        &vendor,
        &launch,
        (sandbox_service, mcp_bearer),
    )
    .await?;
    let has_session_agent = vendor.session_agent(input.session_id).is_some();
    let effective_prompt = if is_new
        && prompt_meta.is_none()
        && !has_session_agent
        && !vendor.passes_system_prompt_at_launch()
        && !system_prompt.is_empty()
    {
        format!("{system_prompt}\n\n{}", input.prompt)
    } else {
        input.prompt.to_owned()
    };
    Ok(TurnContext {
        provider_id,
        model,
        account_id,
        managed,
        effective_prompt,
    })
}

async fn acquire_or_switch_account<H: Host + ?Sized>(
    host: &H,
    provider_id: &str,
    model: &str,
    session_id: &str,
    continuing: bool,
) -> Result<String, HostError> {
    let req = AcquireAccountReq {
        provider_id: provider_id.to_owned(),
        model: model.to_owned(),
        session_id: Some(session_id.to_owned()),
        continuing,
        tried: Vec::new(),
    };
    match call_json::<_, _, AcquireAccountRes>(host, ACCOUNTS_SERVICE, ACQUIRE_ACCOUNT, &req)
        .await?
    {
        AcquireAccountRes::Use { account_id } => Ok(account_id),
        AcquireAccountRes::Switch { from_account_id } => Err(HostError::new(
            "account_switch",
            format!("switching {provider_id} session away from {from_account_id}"),
        )),
        AcquireAccountRes::Cooldown { retry_after_ms } => Err(HostError::new(
            "no_account",
            format!("all {provider_id} accounts are cooling down ({retry_after_ms}ms)"),
        )),
        AcquireAccountRes::Unavailable { message, .. } => Err(HostError::new("no_account", message)),
    }
}

async fn ensure_live_session<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    launch: &LaunchInputs<'_>,
    mcp: (Option<String>, String),
) -> Result<(ManagedSession, bool), HostError> {
    let (sandbox_service, mcp_bearer) = mcp;
    if let Some(existing) = state.supervisor.get(launch.session_id)
        && existing.account_id == launch.account_id
        && existing.provider_id == launch.provider_id
    {
        sync_model(&existing, launch.model).await;
        return Ok((existing, false));
    }
    let acct_dir = state.account_dir(launch.provider_id, launch.account_id);
    let cwd = state.session_cwd(launch.session_id);
    std::fs::create_dir_all(&acct_dir)
        .map_err(|err| HostError::new("fs_error", err.to_string()))?;
    std::fs::create_dir_all(&cwd).map_err(|err| HostError::new("fs_error", err.to_string()))?;
    let (mcp_servers, mut excluded_tools) =
        mcp_server_specs(state, host, launch.session_id, &mcp_bearer).await;
    excluded_tools.extend(crate::mcp::discover_extra_mcp_tools(&mcp_servers).await);
    let in_flight_mcp = register_session_mcp(
        state,
        launch.session_id,
        vendor,
        (sandbox_service, mcp_bearer.clone(), excluded_tools),
    );
    let (client, acp_session_id, is_new, initial_model) = match vendor.transport() {
        VendorTransport::Acp => {
            let (client, sid, is_new) =
                spawn_acp_session(state, host, vendor, launch, (&acct_dir, &cwd, mcp_servers))
                    .await?;
            (client, sid, is_new, String::new())
        }
        VendorTransport::ClaudeStream => {
            let (client, sid, is_new) =
                open_or_resume_claude(state, host, vendor, launch, (&acct_dir, &cwd, &mcp_servers))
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
        old.client.kill().await;
    }
    Ok((managed, is_new))
}

async fn spawn_acp_session<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    launch: &LaunchInputs<'_>,
    paths: (&Path, &Path, Vec<Value>),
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
            let (sid, is_new) = open_or_resume_acp(host, acp, launch, cwd, mcp_servers).await?;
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
) -> Result<(Arc<SessionClient>, String, bool), HostError> {
    let (acct_dir, cwd, mcp_servers) = paths;
    let allowed = crate::mcp::allowed_mcp_server_names(mcp_servers);
    let persisted = persisted_acp_session(host, launch.session_id)
        .await?
        .filter(|existing| existing.account_id == launch.account_id);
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
        client.kill().await;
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
    save_acp_session(host, launch.session_id, launch.account_id, &fresh_sid).await?;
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

async fn compose_system_prompt<H: Host + ?Sized>(host: &H, session_id: &str) -> String {
    let payload = SystemPromptPayload {
        session_id: session_id.to_owned(),
        base: String::new(),
        sections: Vec::new(),
    };
    let Ok(encoded) = encode(&payload) else {
        return String::new();
    };
    let Ok(raw) = host.emit(topics::AGENT_SYSTEM_PROMPT, encoded).await else {
        return String::new();
    };
    let Ok(mut resolved) = decode::<SystemPromptPayload>(raw) else {
        return String::new();
    };
    resolved.sections.sort_by_key(|s| s.priority);
    let mut parts = Vec::new();
    if !resolved.base.trim().is_empty() {
        parts.push(resolved.base.trim().to_owned());
    }
    for section in resolved.sections {
        if !section.content.trim().is_empty() {
            parts.push(section.content.trim().to_owned());
        }
    }
    parts.join("\n\n")
}

fn register_session_mcp(
    state: &AgentCliState,
    session_id: &str,
    vendor: &Arc<dyn AcpVendor>,
    binding: (Option<String>, String, Vec<String>),
) -> Arc<AtomicUsize> {
    let (sandbox_service, bearer, excluded_tools) = binding;
    let in_flight = Arc::new(AtomicUsize::new(0));
    state.mcp_registry.insert(
        session_id.to_owned(),
        SessionMcpAuth {
            bearer,
            sandbox_service,
            vendor: Arc::clone(vendor),
            in_flight: Arc::clone(&in_flight),
            excluded_tools,
            routes: Arc::new(std::sync::RwLock::new(None)),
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
) -> Result<(String, bool), HostError> {
    if let Some(existing) = persisted_acp_session(host, launch.session_id).await?
        && existing.account_id == launch.account_id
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
    save_acp_session(host, launch.session_id, launch.account_id, &fresh).await?;
    Ok((fresh, true))
}

async fn execute_prompt_with_retries<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    ctx: &TurnContext,
    turn: (&str, &str, &[ImageAttachment], u64),
) -> Result<TurnRes, HostError> {
    let (session_id, prompt, images, turn_id) = turn;
    ctx.managed.cancel_requested.store(false, Ordering::SeqCst);
    let guard = ctx.managed.enter_prompt();
    events::emit_ui_updated(host, session_id).await;
    let acct_dir = state.account_dir(&ctx.provider_id, &ctx.account_id);
    for attempt in 0..=state.retry_delays.len() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let prompt_fut = ctx.managed.client.session_prompt(
            &ctx.managed.acp_session_id,
            PromptInput {
                text: prompt,
                images,
            },
            None,
            tx,
        );
        let mut projection = TurnProjection::default();
        let res = drive_prompt(host, session_id, prompt_fut, &mut rx, &mut projection).await;
        let cancelled = ctx.managed.cancel_requested.swap(false, Ordering::SeqCst)
            || res
                .as_ref()
                .ok()
                .and_then(|v| v.get("stopReason").and_then(Value::as_str))
                == Some("cancelled");
        if cancelled {
            drop(guard);
            return events::finish_cancelled(host, session_id, turn_id, projection).await;
        }
        match res {
            Ok(_) => {
                let _ = report_outcome(host, ctx, session_id, AccountOutcome::Success).await;
                ctx.managed
                    .running_step
                    .store(projection.steps, Ordering::Relaxed);
                drop(guard);
                return events::finish_turn(host, session_id, turn_id, projection).await;
            }
            Err(err) => {
                let raw = format!("{}: {}", err.code, err.message);
                let kind =
                    vendor.classify_error(&acct_dir, &ctx.managed.acp_session_id, &raw);
                if matches!(kind, TurnErrorKind::Transient { .. })
                    && attempt < state.retry_delays.len()
                {
                    tokio::time::sleep(state.retry_delays[attempt]).await;
                    continue;
                }
                drop(guard);
                return handle_terminal_error(host, ctx, (session_id, turn_id), kind).await;
            }
        }
    }
    drop(guard);
    events::record_turn_error(host, session_id, turn_id, "exhausted retries", true).await;
    Err(HostError::new("acp_turn_failed", "exhausted retries"))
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

pub(crate) async fn classify_terminal_error<H: Host + ?Sized>(
    host: &H,
    ctx: &TurnContext,
    session_id: &str,
    kind: TurnErrorKind,
) -> Result<(&'static str, String, bool), HostError> {
    match kind {
        TurnErrorKind::UsageLimit { reset_at, message } => {
            let retry_after_secs = reset_at
                .and_then(|ts| u64::try_from(ts.saturating_sub(host.now_secs())).ok())
                .filter(|&s| s > 0);
            let outcome = AccountOutcome::QuotaRefusal {
                retry_after_secs,
                model_scoped: false,
            };
            if matches!(
                report_outcome(host, ctx, session_id, outcome).await?,
                ReportOutcomeRes::Switch { .. }
            ) {
                return Ok(("account_switch", message, false));
            }
            Ok(("usage_limit", message, true))
        }
        TurnErrorKind::Restricted { message } => {
            let outcome = AccountOutcome::Quarantine {
                permanent: true,
                reason: message.clone(),
                allow_switch: false,
            };
            let _ = report_outcome(host, ctx, session_id, outcome).await;
            Ok(("account_restricted", message, true))
        }
        TurnErrorKind::Transient { message }
        | TurnErrorKind::BrokenSession { message }
        | TurnErrorKind::Other { message } => Ok(("acp_turn_failed", message, true)),
    }
}

async fn handle_terminal_error<H: Host + ?Sized>(
    host: &H,
    ctx: &TurnContext,
    turn: (&str, u64),
    kind: TurnErrorKind,
) -> Result<TurnRes, HostError> {
    let (session_id, turn_id) = turn;
    let (code, message, append_error_event) =
        classify_terminal_error(host, ctx, session_id, kind).await?;
    events::record_turn_error(host, session_id, turn_id, &message, append_error_event).await;
    Err(HostError::new(code, message))
}

pub(crate) async fn report_outcome<H: Host + ?Sized>(
    host: &H,
    ctx: &TurnContext,
    session_id: &str,
    outcome: AccountOutcome,
) -> Result<ReportOutcomeRes, HostError> {
    let req = ReportOutcomeReq {
        provider_id: ctx.provider_id.clone(),
        account_id: ctx.account_id.clone(),
        model: ctx.model.clone(),
        session_id: Some(session_id.to_owned()),
        continuing: true,
        outcome,
    };
    call_json(host, ACCOUNTS_SERVICE, REPORT_OUTCOME, &req).await
}

async fn mcp_server_specs<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    session_id: &str,
    bearer: &str,
) -> (Vec<Value>, Vec<String>) {
    let mut servers = Vec::new();
    if let Some(addr) = *state.mcp_addr.lock().unwrap_or_else(|e| e.into_inner()) {
        servers.push(json!({
            "name": "sandbox",
            "type": "http",
            "url": format!("http://{addr}/mcp/{session_id}/sandbox"),
            "headers": [{ "name": "Authorization", "value": format!("Bearer {bearer}") }],
        }));
    }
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
    (list, excluded)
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
