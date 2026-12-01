use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nacho_contracts::agent::{ClearReq, ClearRes, ResumeReq, RunTurnReq, SteerReq, SteerRes, TurnRes};
use nacho_contracts::tools::{CancelTurnReq, TurnStatusReq, TurnStatusRes};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::accounts::{self, AccountChoice, StoredAccount};
use crate::acp::AcpClient;
use crate::events::{self, TurnProjection};
use crate::host::{Host, HostError, call_json, random_hex};
use crate::manifest::{
    LINK_SERVICE, PODMAN_SERVICE, PROFILES_SERVICE, ROOMS_SERVICE, TOPIC_ACCOUNT_SWITCH,
};
use crate::mcp::{McpRegistry, SessionMcpAuth};
use crate::supervisor::{
    DEFAULT_CANCEL_TIMEOUT, ManagedSession, Supervisor, persisted_acp_session_id,
    save_acp_session_id,
};
use crate::vendor::{AcpVendor, TurnErrorKind, VendorLaunchSpec};

pub type ClientFactory =
    Arc<dyn Fn(&VendorLaunchSpec, &Path) -> Result<AcpClient, HostError> + Send + Sync>;

pub struct AgentCliState {
    pub data_dir: PathBuf,
    pub vendors: HashMap<String, Arc<dyn AcpVendor>>,
    pub(crate) supervisor: Arc<Supervisor>,
    pub(crate) mcp_registry: Arc<McpRegistry>,
    pub(crate) mcp_addr: Mutex<Option<SocketAddr>>,
    pub retry_delays: [Duration; 2],
    pub cancel_timeout: Duration,
    pub client_factory: Option<ClientFactory>,
    link_tokens: Mutex<HashMap<String, (String, String)>>,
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
            link_tokens: Mutex::new(HashMap::new()),
            turn_counter: AtomicU32::new(1),
        }
    }

    pub(crate) fn set_mcp_addr(&self, addr: SocketAddr) {
        *self.mcp_addr.lock().unwrap_or_else(|e| e.into_inner()) = Some(addr);
    }

    fn spawn_client(&self, spec: &VendorLaunchSpec, cwd: &Path) -> Result<AcpClient, HostError> {
        if let Some(factory) = &self.client_factory {
            return factory(spec, cwd);
        }
        AcpClient::spawn_from_spec(spec, cwd)
    }

    fn account_dir(&self, provider_id: &str, account_id: &str) -> PathBuf {
        self.data_dir
            .join(provider_id)
            .join("accounts")
            .join(account_id)
    }

    fn session_cwd(&self, session_id: &str) -> PathBuf {
        self.data_dir.join("sessions").join(session_id).join("cwd")
    }
}

#[derive(Deserialize)]
struct ProfileLookupRes {
    profile: ProfileRecord,
}

#[derive(Deserialize)]
struct ProfileRecord {
    provider: String,
    model: String,
}

#[derive(Deserialize)]
struct SessionInfo {
    #[serde(default)]
    room_id: String,
    #[serde(default)]
    host: String,
}

#[derive(Deserialize)]
struct MintTokenRes {
    token: String,
    url: String,
}

struct TurnContext {
    provider_id: String,
    account: StoredAccount,
    managed: ManagedSession,
}

pub(crate) async fn run_turn<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    req: RunTurnReq,
) -> Result<TurnRes, HostError> {
    let ctx = prepare_turn_context(state, host, &req).await?;
    let vendor = vendor_for(state, &ctx.provider_id)?;
    let turn_id = u64::from(state.turn_counter.fetch_add(1, Ordering::Relaxed));
    execute_prompt_with_retries(state, host, &vendor, &ctx, (&req.session_id, &req.prompt, turn_id))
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
    _host: &H,
    req: SteerReq,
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
    match managed
        .client
        .session_steer(&managed.acp_session_id, &req.content)
        .await
    {
        Ok(_) => Ok(SteerRes { queued: 1 }),
        Err(_) => Ok(SteerRes { queued: 0 }),
    }
}

pub(crate) async fn cancel_turn<H: Host + ?Sized>(
    state: &AgentCliState,
    _host: &H,
    req: CancelTurnReq,
) -> Result<(), HostError> {
    state
        .supervisor
        .cancel_turn(&req.session_id, state.cancel_timeout)
        .await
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
    state
        .link_tokens
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&req.session_id);
    state.supervisor.clear(host, &req.session_id).await
}

async fn prepare_turn_context<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    req: &RunTurnReq,
) -> Result<TurnContext, HostError> {
    let (provider_id, model) = resolve_profile_target(host, req).await?;
    let vendor = vendor_for(state, &provider_id)?;
    let info = load_session_info(host, &req.session_id).await;
    let boxed = is_boxed(&info.host);
    if boxed {
        let _ = host
            .call(PODMAN_SERVICE, "box_ensure", json!({ "session_id": &req.session_id }))
            .await?;
    }
    let (link_url, link_token) = ensure_link_token(state, host, &info.room_id, &req.session_id).await;
    let account = select_or_switch_account(host, &provider_id, &req.session_id).await?;
    let mcp_bearer = random_hex(24)?;
    let managed = ensure_live_session(
        state,
        host,
        &vendor,
        (&req.session_id, &account, &model),
        (boxed, link_url, link_token, mcp_bearer),
    )
    .await?;
    Ok(TurnContext {
        provider_id,
        account,
        managed,
    })
}

async fn select_or_switch_account<H: Host + ?Sized>(
    host: &H,
    provider_id: &str,
    session_id: &str,
) -> Result<StoredAccount, HostError> {
    match accounts::select_account(host, provider_id, session_id).await? {
        AccountChoice::Use(account) => Ok(account),
        AccountChoice::Switch { from_account_id } => {
            emit_account_switch(host, session_id, provider_id, &from_account_id).await;
            Err(HostError::new(
                "account_switch",
                format!("switching {provider_id} session away from {from_account_id}"),
            ))
        }
        AccountChoice::Unavailable { message } => Err(HostError::new("no_account", message)),
    }
}

async fn ensure_live_session<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    target: (&str, &StoredAccount, &str),
    mcp: (bool, String, String, String),
) -> Result<ManagedSession, HostError> {
    let (session_id, account, model) = target;
    let (boxed, link_url, link_token, mcp_bearer) = mcp;
    if let Some(existing) = state.supervisor.get(session_id)
        && existing.account_id == account.id
        && existing.provider_id == account.provider_id
    {
        return Ok(existing);
    }
    let acct_dir = state.account_dir(&account.provider_id, &account.id);
    let cwd = state.session_cwd(session_id);
    std::fs::create_dir_all(&acct_dir)
        .map_err(|err| HostError::new("fs_error", err.to_string()))?;
    std::fs::create_dir_all(&cwd).map_err(|err| HostError::new("fs_error", err.to_string()))?;
    let in_flight_mcp = register_session_mcp(state, session_id, vendor, (boxed, link_url, link_token, mcp_bearer.clone()));
    let spec = vendor.prepare_launch(&acct_dir, &cwd, session_id)?;
    let client = Arc::new(state.spawn_client(&spec, &cwd)?);
    client.initialize().await?;
    let mcp_servers = mcp_server_specs(state, session_id, &mcp_bearer);
    let acp_session_id = open_or_resume_acp(host, &client, session_id, &cwd, mcp_servers).await?;
    if !model.is_empty() {
        let _ = client
            .session_set_config_option(&acp_session_id, "model", json!(model))
            .await;
    }
    let managed = ManagedSession {
        client,
        acp_session_id,
        account_id: account.id.clone(),
        provider_id: account.provider_id.clone(),
        in_flight_prompts: Arc::new(AtomicUsize::new(0)),
        in_flight_mcp,
        last_activity: Arc::new(Mutex::new(Instant::now())),
        running_step: Arc::new(AtomicU32::new(0)),
    };
    if let Some(old) = state.supervisor.insert(session_id.to_owned(), managed.clone()) {
        old.client.kill().await;
    }
    Ok(managed)
}

fn register_session_mcp(
    state: &AgentCliState,
    session_id: &str,
    vendor: &Arc<dyn AcpVendor>,
    mcp: (bool, String, String, String),
) -> Arc<AtomicUsize> {
    let (boxed, link_url, link_token, bearer) = mcp;
    let in_flight = Arc::new(AtomicUsize::new(0));
    state.mcp_registry.insert(
        session_id.to_owned(),
        SessionMcpAuth {
            bearer,
            boxed,
            link_url,
            link_token,
            vendor: Arc::clone(vendor),
            in_flight: Arc::clone(&in_flight),
            dyna_tool_services: Arc::new(Mutex::new(HashMap::new())),
        },
    );
    in_flight
}

async fn open_or_resume_acp<H: Host + ?Sized>(
    host: &H,
    client: &AcpClient,
    session_id: &str,
    cwd: &Path,
    mcp_servers: Vec<Value>,
) -> Result<String, HostError> {
    if let Some(existing) = persisted_acp_session_id(host, session_id).await?
        && client
            .session_resume(&existing, cwd, mcp_servers.clone())
            .await
            .is_ok()
    {
        return Ok(existing);
    }
    let fresh = client.session_new(cwd, mcp_servers, None).await?;
    save_acp_session_id(host, session_id, &fresh).await?;
    Ok(fresh)
}

async fn execute_prompt_with_retries<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    vendor: &Arc<dyn AcpVendor>,
    ctx: &TurnContext,
    turn: (&str, &str, u64),
) -> Result<TurnRes, HostError> {
    let (session_id, prompt, turn_id) = turn;
    let _guard = ctx.managed.enter_prompt();
    let acct_dir = state.account_dir(&ctx.provider_id, &ctx.account.id);
    for attempt in 0..=state.retry_delays.len() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let prompt_fut = ctx
            .managed
            .client
            .session_prompt(&ctx.managed.acp_session_id, prompt, None, tx);
        let mut projection = TurnProjection::default();
        let res = drive_prompt(host, session_id, prompt_fut, &mut rx, &mut projection).await;
        match res {
            Ok(_) => {
                accounts::clear_limit(host, &ctx.account.id).await?;
                ctx.managed
                    .running_step
                    .store(projection.steps, Ordering::Relaxed);
                return events::finish_turn(host, session_id, turn_id, projection).await;
            }
            Err(err) => {
                let kind =
                    vendor.classify_error(&acct_dir, &ctx.managed.acp_session_id, &err.message);
                if matches!(kind, TurnErrorKind::Transient { .. })
                    && attempt < state.retry_delays.len()
                {
                    tokio::time::sleep(state.retry_delays[attempt]).await;
                    continue;
                }
                return handle_terminal_error(host, ctx, session_id, kind).await;
            }
        }
    }
    Err(HostError::new("acp_turn_failed", "exhausted retries"))
}

async fn drive_prompt<H, F>(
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

async fn handle_terminal_error<H: Host + ?Sized>(
    host: &H,
    ctx: &TurnContext,
    session_id: &str,
    kind: TurnErrorKind,
) -> Result<TurnRes, HostError> {
    match kind {
        TurnErrorKind::UsageLimit { reset_at, message } => {
            accounts::record_usage_limit(host, &ctx.account.id, reset_at).await?;
            if accounts::has_other_eligible(host, &ctx.provider_id, &ctx.account.id).await? {
                emit_account_switch(host, session_id, &ctx.provider_id, &ctx.account.id).await;
                return Err(HostError::new("account_switch", message));
            }
            Err(HostError::new("usage_limit", message))
        }
        TurnErrorKind::Restricted { message } => {
            accounts::quarantine_account(host, &ctx.account.id, &message).await?;
            Err(HostError::new("account_restricted", message))
        }
        TurnErrorKind::Transient { message }
        | TurnErrorKind::BrokenSession { message }
        | TurnErrorKind::Other { message } => Err(HostError::new("acp_turn_failed", message)),
    }
}

async fn emit_account_switch<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    vendor: &str,
    from_account_id: &str,
) {
    let _ = host
        .emit(
            TOPIC_ACCOUNT_SWITCH,
            json!({
                "session_id": session_id,
                "vendor": vendor,
                "from_account_id": from_account_id,
            }),
        )
        .await;
}

fn mcp_server_specs(state: &AgentCliState, session_id: &str, bearer: &str) -> Vec<Value> {
    let Some(addr) = *state.mcp_addr.lock().unwrap_or_else(|e| e.into_inner()) else {
        return Vec::new();
    };
    let header = format!("Bearer {bearer}");
    ["box", "dyna"]
        .into_iter()
        .map(|name| {
            json!({
                "name": name,
                "type": "http",
                "url": format!("http://{addr}/mcp/{session_id}/{name}"),
                "headers": [{ "name": "Authorization", "value": header }],
            })
        })
        .collect()
}

fn vendor_for(state: &AgentCliState, provider_id: &str) -> Result<Arc<dyn AcpVendor>, HostError> {
    state.vendors.get(provider_id).cloned().ok_or_else(|| {
        HostError::new(
            "unknown_provider",
            format!("no agent-cli vendor registered for '{provider_id}'"),
        )
    })
}

async fn resolve_profile_target<H: Host + ?Sized>(
    host: &H,
    req: &RunTurnReq,
) -> Result<(String, String), HostError> {
    let name = req.model_config.model.trim();
    if let Ok(found) = call_json::<_, _, ProfileLookupRes>(
        host,
        PROFILES_SERVICE,
        "get",
        &json!({ "name": name }),
    )
    .await
    {
        return Ok((found.profile.provider, found.profile.model));
    }
    Ok((req.model_config.provider.clone(), name.to_owned()))
}

async fn load_session_info<H: Host + ?Sized>(host: &H, session_id: &str) -> SessionInfo {
    call_json(
        host,
        ROOMS_SERVICE,
        "get_session",
        &json!({ "session_id": session_id }),
    )
    .await
    .unwrap_or(SessionInfo {
        room_id: String::new(),
        host: String::new(),
    })
}

async fn ensure_link_token<H: Host + ?Sized>(
    state: &AgentCliState,
    host: &H,
    room_id: &str,
    session_id: &str,
) -> (String, String) {
    if let Some(pair) = state
        .link_tokens
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(session_id)
        .cloned()
    {
        return pair;
    }
    let res = call_json::<_, _, MintTokenRes>(
        host,
        LINK_SERVICE,
        "mint_token",
        &json!({ "room_id": room_id, "session_id": session_id }),
    )
    .await;
    match res {
        Ok(minted) => {
            let pair = (minted.url, minted.token);
            state
                .link_tokens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(session_id.to_owned(), pair.clone());
            pair
        }
        Err(_) => (String::new(), String::new()),
    }
}

fn is_boxed(host_name: &str) -> bool {
    let trimmed = host_name.trim();
    !trimmed.is_empty() && trimmed != "local"
}
