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
use runtime_process::ProcessRuntime;
use serde_json::{Value, json};

#[cfg(test)]
pub(crate) use crate::mcp_launch::TOPIC_AGENT_CLI_MCP_SERVERS;

use crate::acp::AcpClient;
use crate::claude::config::{cleanup_session_files, extract_session_id_from_args};
use crate::client::SessionClient;
use crate::events;
use crate::host::{Host, HostError, decode, encode, random_hex};
use crate::installer::UiNotifier;
use crate::mcp::{McpRegistry, PendingMcp};
use crate::session_binding;
use crate::supervisor::{
    DEFAULT_CANCEL_TIMEOUT, ManagedSession, StartupToken, Supervisor, save_acp_session,
};
use crate::tool_admission::TurnAdmission;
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
    pub(crate) mcp_addr: Option<SocketAddr>,
    pub(crate) require_rooms_admission: bool,
    pub(crate) defer_attachment_paths: bool,
    pub cancel_timeout: Duration,
    pub client_factory: Option<ClientFactory>,
    process_runtime: Arc<dyn ProcessRuntime>,
    ui_notifier: Mutex<Option<UiNotifier>>,
}

impl AgentCliState {
    pub fn new(
        data_dir: PathBuf,
        vendors: Vec<Arc<dyn AcpVendor>>,
        process_runtime: Arc<dyn ProcessRuntime>,
    ) -> Self {
        let vendors = vendors.into_iter().map(|v| (v.provider().id, v)).collect();
        Self {
            data_dir,
            vendors,
            supervisor: Arc::new(Supervisor::default()),
            mcp_registry: Arc::new(McpRegistry::default()),
            mcp_addr: None,
            require_rooms_admission: false,
            defer_attachment_paths: false,
            cancel_timeout: DEFAULT_CANCEL_TIMEOUT,
            client_factory: None,
            process_runtime,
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

    pub(crate) fn process_runtime(&self) -> Arc<dyn ProcessRuntime> {
        Arc::clone(&self.process_runtime)
    }

    async fn spawn_client(
        &self,
        transport: VendorTransport,
        spec: &VendorLaunchSpec,
        cwd: &Path,
        mcp_policy: (Vec<String>, Option<&str>),
    ) -> Result<SessionClient, HostError> {
        if let Some(factory) = &self.client_factory {
            return factory(transport, spec, cwd);
        }
        SessionClient::spawn_via_runtime(
            self.process_runtime(),
            transport,
            spec,
            cwd,
            mcp_policy,
        )
        .await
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
    pub(crate) startup_cancelled: Arc<AtomicBool>,
}

pub(crate) struct TurnLaunchInput<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) turn_id: u64,
    pub(crate) provider: &'a str,
    pub(crate) model: &'a str,
    pub(crate) prompt: &'a str,
    pub(crate) system_prompt: &'a str,
    pub(crate) admission: TurnAdmission<'a>,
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
        crate::attachments::InlineMode::for_steer(
            managed.supports_vision.load(Ordering::SeqCst),
            state.defer_attachment_paths,
        ),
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
    state.mcp_registry.revoke_or_remove(&req.session_id);
    cleanup_session_files(&state.data_dir.join("sessions").join(&req.session_id));
    events::clear_stream(host, &req.session_id).await;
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
    direct_tool: Option<&'a str>,
}

pub(crate) enum PrepareTurnError {
    Local(HostError),
    Refused(HostError),
}

impl From<HostError> for PrepareTurnError {
    fn from(error: HostError) -> Self {
        Self::Local(error)
    }
}

pub(crate) async fn prepare_turn<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    input: TurnLaunchInput<'_>,
    startup: &StartupToken<'_>,
) -> Result<TurnContext, PrepareTurnError> {
    let provider_id = input.provider.trim().to_owned();
    let model = input.model.trim().to_owned();
    let vendor = vendor_for(state, &provider_id)?;
    let (account_id, direct_tool) = match input.admission {
        TurnAdmission::Unmanaged(account) => {
            (resolve_single_account(state, &provider_id, account), None)
        }
        TurnAdmission::Managed {
            account_id,
            direct_tool,
        } => (account_id.to_owned(), direct_tool),
    };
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
        direct_tool: direct_tool.as_deref(),
    };
    let (managed, is_new) = ensure_live_session(state, host, &vendor, &launch, mcp_bearer).await?;
    if startup.cancelled() {
        if is_new
            && let Some(launched) = state.supervisor.remove(input.session_id)
        {
            let _ = launched.client.kill().await;
        }
        return Err(cancelled_before_start());
    }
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
        startup_cancelled: startup.cancelled_flag(),
    })
}

fn cancelled_before_start() -> PrepareTurnError {
    PrepareTurnError::Refused(HostError::new(
        "cancelled_before_start",
        "The turn was cancelled before it started.",
    ))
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
    bearer: String,
) -> Result<(ManagedSession, bool), PrepareTurnError> {
    let (sid, provider, account) = (launch.session_id, launch.provider_id, launch.account_id);
    let supervisor = &state.supervisor;
    let account_dir = state.account_dir(provider, account);
    let abandoned = session_binding::abandoned(host, sid).await?;
    let abandoned_id = abandoned
        .as_ref()
        .filter(|owner| owner.provider_id == provider && owner.account_id == account)
        .map(|owner| owner.native_session_id.as_str());
    if let Some(existing) = supervisor.get(sid) {
        if existing.account_id == account && existing.provider_id == provider {
            reuse_live_session(
                state,
                host,
                vendor,
                launch,
                (&existing, abandoned_id, &account_dir),
            )
            .await?;
            return Ok((existing, false));
        }
        existing.require_idle().map_err(PrepareTurnError::Refused)?;
    }
    let resume = supervisor
        .reusable_session_id(
            host,
            sid,
            (provider, account),
            vendor.provider().supports_quota_handoff(),
        )
        .await?;
    if let Some(resume_id) = resume.as_deref()
        && (Some(resume_id) == abandoned_id
            || !state.mcp_registry.resume_matches(
                sid,
                (provider, account, resume_id),
                launch.direct_tool,
            ))
    {
        return Err(abandoned_conversation());
    }
    let launched = launch_session(state, host, vendor, launch, (bearer, resume))
        .await
        .map_err(|err| pre_prompt_failure(&**vendor, &account_dir, "", err, host.now_secs()))?;
    let (managed, is_new) = finish_launch(
        host,
        vendor,
        launch,
        launched,
        (&account_dir, abandoned.as_ref()),
    )
    .await?;
    if let Some(old) = supervisor.insert(sid.to_owned(), managed.clone()) {
        let _ = old.client.kill().await;
    }
    Ok((managed, is_new))
}

async fn reuse_live_session<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    launch: &LaunchInputs<'_>,
    (existing, abandoned_id, account_dir): (&ManagedSession, Option<&str>, &Path),
) -> Result<(), PrepareTurnError> {
    if Some(existing.acp_session_id.as_str()) == abandoned_id {
        return Err(abandoned_conversation());
    }
    let sid = launch.session_id;
    let exclusions = state
        .mcp_registry
        .reuse_exclusions(sid, &existing.in_flight_mcp, launch.direct_tool)
        .ok_or_else(abandoned_conversation)?;
    if launch.direct_tool.is_some() {
        crate::mcp::cli_tool_defs(host, sid, &exclusions, launch.direct_tool).await?;
    }
    if let Err(error) = sync_live_model(host, vendor, (existing, false), launch, account_dir).await
    {
        if model_switch_refused(&error) {
            let owner = existing.owner();
            state.mcp_registry.retire_cli(sid, Some(&owner))?;
            session_binding::abandon(host, sid, &owner).await?;
        }
        return Err(error);
    }
    Ok(())
}

fn model_switch_refused(failure: &PrepareTurnError) -> bool {
    matches!(failure, PrepareTurnError::Refused(error) if error.code == "model_switch_unsupported")
}

fn abandoned_conversation() -> PrepareTurnError {
    PrepareTurnError::Refused(HostError::new(
        "conversation_reset_required",
        "Reset the abandoned CLI conversation before opening a replacement.",
    ))
}

struct LaunchedSession<'a> {
    managed: ManagedSession,
    is_new: bool,
    pending: PendingMcp<'a>,
}

async fn launch_session<'a, H: Host + ?Sized>(
    state: &'a AgentCliState,
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    launch: &LaunchInputs<'a>,
    credentials: (String, Option<String>),
) -> Result<LaunchedSession<'a>, HostError> {
    let (bearer, resume) = credentials;
    let (sid, provider, account) = (launch.session_id, launch.provider_id, launch.account_id);
    let acct_dir = state.account_dir(provider, account);
    let cwd = state.session_cwd(sid);
    std::fs::create_dir_all(&acct_dir)
        .map_err(|err| HostError::new("fs_error", err.to_string()))?;
    std::fs::create_dir_all(&cwd).map_err(|err| HostError::new("fs_error", err.to_string()))?;
    let launch_span =
        tracing::debug_span!(target: "dyna_acp_cli", "cli_launch", resume = resume.is_some());
    let (mcp_servers, pending) = tracing::Instrument::instrument(
        crate::mcp_launch::prepare(state, host, vendor, (sid, launch.direct_tool), bearer),
        launch_span,
    )
    .await?;
    let (client, acp_session_id, is_new, initial_model) = match vendor.transport() {
        VendorTransport::Acp => {
            let paths = (acct_dir.as_path(), cwd.as_path(), mcp_servers, resume);
            let (client, sid, is_new) = spawn_acp_session(state, vendor, launch, paths).await?;
            (client, sid, is_new, String::new())
        }
        VendorTransport::ClaudeStream => {
            let paths = (
                acct_dir.as_path(),
                cwd.as_path(),
                mcp_servers.as_slice(),
                resume,
            );
            let (client, sid, is_new) = open_or_resume_claude(state, vendor, launch, paths).await?;
            (client, sid, is_new, launch.model.to_owned())
        }
    };
    let managed = ManagedSession {
        client,
        acp_session_id,
        account_id: account.to_owned(),
        provider_id: provider.to_owned(),
        applied_model: Arc::new(Mutex::new(initial_model)),
        in_flight_prompts: Arc::new(AtomicUsize::new(0)),
        in_flight_mcp: Arc::clone(&pending.in_flight),
        last_activity: Arc::new(Mutex::new(Instant::now())),
        running_step: Arc::new(AtomicU32::new(0)),
        supports_vision: Arc::new(AtomicBool::new(false)),
        cancel_requested: Arc::new(AtomicBool::new(false)),
    };
    Ok(LaunchedSession {
        managed,
        is_new,
        pending,
    })
}

async fn spawn_acp_session(
    state: &AgentCliState,
    vendor: &Arc<dyn AcpVendor>,
    launch: &LaunchInputs<'_>,
    paths: (&Path, &Path, Vec<Value>, Option<String>),
) -> Result<(Arc<SessionClient>, String, bool), HostError> {
    let (acct_dir, cwd, mcp_servers, resume_id) = paths;
    let ctx = LaunchContext {
        account_dir: acct_dir,
        session_cwd: cwd,
        session_id: launch.session_id,
        model: launch.model,
        system_prompt: launch.system_prompt,
        mcp_servers: &mcp_servers,
        resume_session_id: None,
        direct_tool: launch.direct_tool,
    };
    let spec = vendor.prepare_launch(&ctx)?;
    let allowed = crate::mcp::allowed_mcp_server_names(&mcp_servers);
    let client = Arc::new(
        state
            .spawn_client(
                VendorTransport::Acp,
                &spec,
                cwd,
                (allowed, launch.direct_tool),
            )
            .await?,
    );
    client.initialize().await?;
    let (sid, is_new) = match &*client {
        SessionClient::Acp(acp) => {
            let (sid, is_new) =
                open_or_resume_acp(acp, launch, (cwd, mcp_servers), resume_id).await?;
            if let Some(agent) = vendor.session_agent(launch.session_id) {
                acp.session_set_config_option(&sid, "agent", json!(agent))
                    .await?;
            }
            (sid, is_new)
        }
        SessionClient::Claude(claude) => (claude.session_id().to_owned(), true),
    };
    Ok((client, sid, is_new))
}

async fn open_or_resume_claude(
    state: &AgentCliState,
    vendor: &Arc<dyn AcpVendor>,
    launch: &LaunchInputs<'_>,
    paths: (&Path, &Path, &[Value], Option<String>),
) -> Result<(Arc<SessionClient>, String, bool), HostError> {
    let (acct_dir, cwd, mcp_servers, resume_id) = paths;
    let allowed = crate::mcp::allowed_mcp_server_names(mcp_servers);
    let ctx = LaunchContext {
        account_dir: acct_dir,
        session_cwd: cwd,
        session_id: launch.session_id,
        model: launch.model,
        system_prompt: launch.system_prompt,
        mcp_servers,
        resume_session_id: None,
        direct_tool: launch.direct_tool,
    };
    if let Some(sid) = resume_id {
        let ctx = LaunchContext {
            resume_session_id: Some(&sid),
            ..ctx
        };
        let spec = vendor.prepare_launch(&ctx)?;
        let client = Arc::new(
            state
                .spawn_client(
                    VendorTransport::ClaudeStream,
                    &spec,
                    cwd,
                    (allowed.clone(), launch.direct_tool),
                )
                .await?,
        );
        client.initialize().await?;
        return Ok((client, sid, false));
    }
    let spec = vendor.prepare_launch(&ctx)?;
    let fresh_sid = extract_session_id_from_args(&spec.args)
        .unwrap_or_else(|| format!("claude_{}", launch.session_id));
    let client = Arc::new(
        state
            .spawn_client(
                VendorTransport::ClaudeStream,
                &spec,
                cwd,
                (allowed, launch.direct_tool),
            )
            .await?,
    );
    client.initialize().await?;
    Ok((client, fresh_sid, true))
}

async fn sync_live_model<H: Host + ?Sized>(
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    (managed, is_new): (&ManagedSession, bool),
    launch: &LaunchInputs<'_>,
    account_dir: &Path,
) -> Result<(), PrepareTurnError> {
    let current = managed
        .applied_model
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .clone();
    if launch.model.is_empty() || current == launch.model {
        return Ok(());
    }
    if let Err(err) = managed
        .client
        .session_set_model(&managed.acp_session_id, launch.model)
        .await
    {
        let failure = pre_prompt_failure(
            &**vendor,
            account_dir,
            &managed.acp_session_id,
            err,
            host.now_secs(),
        );
        if !is_new && matches!(&failure, PrepareTurnError::Refused(err) if err.code == "acp_-32601")
        {
            return Err(PrepareTurnError::Refused(HostError::new(
                "model_switch_unsupported",
                "This CLI cannot switch models in the existing conversation.",
            )));
        }
        return Err(failure);
    }
    *managed
        .applied_model
        .lock()
        .unwrap_or_else(|err| err.into_inner()) = launch.model.to_owned();
    Ok(())
}

fn pre_prompt_failure(
    vendor: &dyn AcpVendor,
    account_dir: &Path,
    native_id: &str,
    err: HostError,
    now: i64,
) -> PrepareTurnError {
    if !err.is_vendor_reply() {
        return PrepareTurnError::Local(err);
    }
    let err = match vendor.classify_error(account_dir, native_id, &err, now) {
        TurnErrorKind::Restricted { message } => HostError::new("account_restricted", message),
        _ => err,
    };
    PrepareTurnError::Refused(err)
}

async fn configure_launched_session<H: Host + ?Sized>(
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    launch: &LaunchInputs<'_>,
    (managed, is_new): (&ManagedSession, bool),
    (account_dir, abandoned): (&Path, Option<&dyna_accounts_contracts::NativeSessionOwner>),
) -> Result<(), PrepareTurnError> {
    let owner = managed.owner();
    if is_new && abandoned == Some(&owner) {
        return Err(PrepareTurnError::Refused(HostError::new(
            "same_native_id_returned",
            "The CLI returned the abandoned conversation instead of starting a fresh one.",
        )));
    }
    sync_live_model(host, vendor, (managed, is_new), launch, account_dir).await?;
    if is_new {
        save_acp_session(
            host,
            launch.session_id,
            &owner.provider_id,
            &owner.account_id,
            &owner.native_session_id,
        )
        .await?;
        if abandoned.is_some() {
            session_binding::clear_abandonment(host, launch.session_id).await?;
        }
    }
    Ok(())
}

async fn finish_launch<H: Host + ?Sized>(
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    launch: &LaunchInputs<'_>,
    launched: LaunchedSession<'_>,
    binding: (&Path, Option<&dyna_accounts_contracts::NativeSessionOwner>),
) -> Result<(ManagedSession, bool), PrepareTurnError> {
    let LaunchedSession {
        managed,
        is_new,
        pending,
    } = launched;
    let ready =
        match configure_launched_session(host, vendor, launch, (&managed, is_new), binding).await {
            Ok(()) => pending
                .finish(managed.owner())
                .map_err(PrepareTurnError::from),
            Err(error) => {
                drop(pending);
                if model_switch_refused(&error) {
                    session_binding::abandon(host, launch.session_id, &managed.owner())
                        .await
                        .map_err(PrepareTurnError::from)
                        .and(Err(error))
                } else {
                    Err(error)
                }
            }
        };
    if let Err(error) = ready {
        let _ = managed.client.kill().await;
        return Err(error);
    }
    Ok((managed, is_new))
}

async fn open_or_resume_acp(
    client: &AcpClient,
    launch: &LaunchInputs<'_>,
    paths: (&Path, Vec<Value>),
    resume_id: Option<String>,
) -> Result<(String, bool), HostError> {
    let (cwd, mcp_servers) = paths;
    if let Some(sid) = resume_id {
        client
            .session_resume(&sid, cwd, mcp_servers, launch.prompt_meta.clone())
            .await?;
        return Ok((sid, false));
    }
    let fresh = client
        .session_new(cwd, mcp_servers, launch.prompt_meta.clone())
        .await?;
    Ok((fresh, true))
}

pub(crate) fn classify_terminal_error(
    now_secs: i64,
    kind: TurnErrorKind,
) -> (&'static str, String) {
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
        TurnErrorKind::AuthExpired { message } => (ProviderErrorKind::AuthExpired.code(), message),
        TurnErrorKind::Transient { message }
        | TurnErrorKind::BrokenSession { message }
        | TurnErrorKind::Other { message } => ("acp_turn_failed", message),
    }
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
