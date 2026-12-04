use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use nacho_contracts::services;
use nacho_contracts::timer::{CancelOwnerTimersReq, ScheduleTimerReq};
use nacho_contracts::ui::UiActionReq;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use crate::discovery::{DiscoveryDeps, RouteDiscovery, RouteDiscoveryConfig};
use crate::files::ConnectFiles;
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, SWEEP_INTERVAL_MS, SWEEP_TIMER_ID, TOPIC_ROUTES_UPDATED,
    TOPIC_SWEEP, VERSION,
};
use crate::models::{
    ApproveDeviceReq, AuthCredentials, AuthOutcome, ConnectConfig, ConnectError, ConnectSession,
    ExchangeOutcome, ExchangeReq, HandoffReq, HandoffRes, HelloRes, MintRes, RenewRes,
    ReportedEndpoint, RevokeDeviceReq, RevokeRes, RevokeSessionReq, RoutesRes, SetSettingsReq,
    StatusRes,
};
use crate::operations::LinkOperations;
use crate::sessions::SessionManager;
use crate::settings::{self, Parts, Ui};
use crate::store;
use crate::tunnel::{CloudflaredRunner, TunnelContext, TunnelRunner, TunnelSupervisor};

struct DispatchHandles {
    host: Arc<dyn Host>,
    ops: Arc<LinkOperations>,
    sessions: Arc<SessionManager>,
    discovery: Arc<RouteDiscovery>,
}

struct MountedState {
    host: Arc<dyn Host>,
    ops: Arc<LinkOperations>,
    sessions: Arc<SessionManager>,
    discovery: Arc<RouteDiscovery>,
    tunnel: Arc<TunnelSupervisor>,
    routes: Arc<Mutex<Vec<ReportedEndpoint>>>,
    relay: Option<String>,
}

pub struct DynaConnectNativePlugin {
    mounted: Mutex<Option<MountedState>>,
    runner: Arc<dyn TunnelRunner>,
    discovery_deps: DiscoveryDeps,
    route_updates: broadcast::Sender<()>,
    session_updates: watch::Sender<()>,
    ui: Ui,
}

impl DynaConnectNativePlugin {
    pub fn new() -> Self {
        Self::with_runner(Arc::new(CloudflaredRunner))
    }

    pub fn with_runner(runner: Arc<dyn TunnelRunner>) -> Self {
        Self {
            mounted: Mutex::new(None),
            runner,
            discovery_deps: DiscoveryDeps::default(),
            route_updates: broadcast::channel(1).0,
            session_updates: watch::channel(()).0,
            ui: Ui::default(),
        }
    }

    pub fn with_discovery_deps(mut self, deps: DiscoveryDeps) -> Self {
        self.discovery_deps = deps;
        self
    }

    pub fn subscribe_route_updates(&self) -> broadcast::Receiver<()> {
        self.route_updates.subscribe()
    }

    pub fn subscribe_session_state(&self) -> watch::Receiver<()> {
        self.session_updates.subscribe()
    }

    pub async fn is_session_valid(&self, id: &str) -> bool {
        let Ok((host, _)) = self.session_handles() else {
            return false;
        };
        crate::sessions::is_session_valid(host.as_ref(), id).await
    }

    pub fn set_discovered_routes(&self, routes: Vec<ReportedEndpoint>) {
        if let Some(state) = self
            .mounted
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
        {
            *state.routes.lock().unwrap_or_else(|err| err.into_inner()) = routes;
            state.tunnel.wake();
        }
    }

    pub async fn hello(&self, origin: &str, nonce: &str) -> Result<HelloRes, ConnectError> {
        let (host, sessions) = self.session_handles()?;
        sessions.hello(host.as_ref(), origin, nonce).await
    }

    pub async fn mint(
        &self,
        request_origin: &str,
        jws_body: &str,
    ) -> Result<MintRes, ConnectError> {
        let (host, sessions) = self.session_handles()?;
        sessions.mint(host.as_ref(), request_origin, jws_body).await
    }

    pub async fn revoke(&self, jws_body: &str) -> Result<RevokeRes, ConnectError> {
        let (host, sessions) = self.session_handles()?;
        let revoked = sessions.revoke(host.as_ref(), jws_body).await?;
        settings::notify(host.as_ref()).await;
        Ok(revoked)
    }

    pub async fn exchange(
        &self,
        origin: &str,
        req: ExchangeReq,
    ) -> Result<ExchangeOutcome, ConnectError> {
        let (host, sessions) = self.session_handles()?;
        let outcome = sessions.exchange(host.as_ref(), origin, req).await?;
        settings::notify(host.as_ref()).await;
        Ok(outcome)
    }

    pub async fn renew(
        &self,
        origin: &str,
        session: &ConnectSession,
        proof: &str,
    ) -> Result<RenewRes, ConnectError> {
        let (host, sessions) = self.session_handles()?;
        sessions.renew(host.as_ref(), origin, session, proof).await
    }

    pub async fn authenticate(&self, creds: AuthCredentials) -> Result<AuthOutcome, ConnectError> {
        let (host, sessions) = self.session_handles()?;
        sessions.authenticate(host.as_ref(), creds).await
    }

    pub async fn handoff(
        &self,
        origin: &str,
        session: &ConnectSession,
        req: HandoffReq,
    ) -> Result<HandoffRes, ConnectError> {
        let (host, sessions) = self.session_handles()?;
        sessions.handoff(host.as_ref(), origin, session, req).await
    }

    pub async fn logout(&self, session_id: &str) -> Result<(), ConnectError> {
        let (host, sessions) = self.session_handles()?;
        sessions.logout(host.as_ref(), session_id).await?;
        settings::notify(host.as_ref()).await;
        Ok(())
    }

    pub async fn routes(
        &self,
        origin: &str,
        session: Option<&ConnectSession>,
    ) -> Result<RoutesRes, ConnectError> {
        let (host, sessions) = self.session_handles()?;
        sessions.get_routes(host.as_ref(), origin, session).await
    }

    pub async fn status(&self) -> Result<StatusRes, ConnectError> {
        let handles = self
            .all_handles()
            .map_err(|err| ConnectError::InvalidState(err.to_string()))?;
        handles.ops.status(handles.host.as_ref()).await
    }

    pub async fn refresh_routes(&self) -> Result<Vec<ReportedEndpoint>, ConnectError> {
        let handles = self
            .all_handles()
            .map_err(|err| ConnectError::InvalidState(err.to_string()))?;
        handles.discovery.refresh(handles.host.as_ref()).await
    }

    pub async fn is_linked(&self) -> bool {
        self.status().await.is_ok_and(|s| s.linked)
    }

    pub fn has_static_token(&self) -> bool {
        self.session_handles()
            .is_ok_and(|(_, sessions)| sessions.has_static_token())
    }

    pub async fn find_session_for_renew(
        &self,
        creds: &AuthCredentials,
    ) -> Result<Option<ConnectSession>, ConnectError> {
        let (host, sessions) = self.session_handles()?;
        sessions.find_session_for_renew(host.as_ref(), creds).await
    }

    pub async fn issue_handoff(
        &self,
        origin: &str,
        session: &ConnectSession,
        target: String,
    ) -> Result<HandoffRes, ConnectError> {
        let (host, sessions) = self.session_handles()?;
        sessions
            .issue_handoff(host.as_ref(), origin, session, target)
            .await
    }

    pub async fn is_verified_origin(&self, origin: &str) -> bool {
        let Ok((host, sessions)) = self.session_handles() else {
            return false;
        };
        sessions.is_verified_origin(host.as_ref(), origin).await
    }

    fn session_handles(&self) -> Result<(Arc<dyn Host>, Arc<SessionManager>), ConnectError> {
        self.mounted
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .map(|m| (Arc::clone(&m.host), Arc::clone(&m.sessions)))
            .ok_or_else(|| ConnectError::InvalidState("dyna.connect is not mounted".to_owned()))
    }

    fn all_handles(&self) -> Result<DispatchHandles, KernelError> {
        self.mounted
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .map(|m| DispatchHandles {
                host: Arc::clone(&m.host),
                ops: Arc::clone(&m.ops),
                sessions: Arc::clone(&m.sessions),
                discovery: Arc::clone(&m.discovery),
            })
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.connect plugin is not mounted"))
    }
}

impl DynaConnectNativePlugin {
    fn ui_parts(&self) -> Result<Parts, KernelError> {
        self.mounted
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .as_ref()
            .map(|m| Parts {
                host: Arc::clone(&m.host),
                ops: Arc::clone(&m.ops),
                sessions: Arc::clone(&m.sessions),
                relay: m.relay.clone(),
            })
            .ok_or_else(|| KernelError::plugin("not_mounted", "dyna.connect plugin is not mounted"))
    }

    async fn invoke_ui(
        &self,
        parts: &Parts,
        method: &str,
        value: Value,
    ) -> Result<Payload, KernelError> {
        if method == "render_ui" {
            let req: RenderReq = decode(value).map_err(host_to_kernel)?;
            if req.slot != settings::SLOT {
                return Err(host_to_kernel(settings::unknown_slot(&req.slot)));
            }
            return Payload::json(&settings::render(parts, &self.ui).await);
        }
        let req: UiActionReq = decode(value).map_err(host_to_kernel)?;
        let res = settings::handle_action(parts, &self.ui, req).await;
        settings::notify(parts.host.as_ref()).await;
        Payload::json(&res)
    }
}

#[derive(serde::Deserialize)]
struct RenderReq {
    slot: String,
}

const MUTATING: [&str; 8] = [
    "start_link",
    "cancel_link",
    "unlink",
    "revoke_session",
    "approve_device",
    "revoke_device",
    "set_settings",
    "refresh_routes",
];

impl Default for DynaConnectNativePlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
struct ContextHost {
    ctx: Context,
    session_updates: watch::Sender<()>,
}

impl Host for ContextHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&input).map_err(host_error)?;
            let response = ctx
                .call_service(service, method, payload)
                .await
                .map_err(host_error)?;
            response_json(&response)
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        let ctx = self.ctx.clone();
        Box::pin(async move {
            let payload = Payload::json(&data).map_err(host_error)?;
            let response = ctx.emit(topic, payload).await.map_err(host_error)?;
            response_json(&response)
        })
    }

    fn session_state_changed(&self) {
        self.session_updates.send_replace(());
    }
}

impl PluginInstance for DynaConnectNativePlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: ID.to_owned(),
            version: VERSION.to_owned(),
            provides: PROVIDES.map(str::to_owned).to_vec(),
            requires: REQUIRES.map(str::to_owned).to_vec(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let cfg: ConnectConfig = if config.body.is_empty() {
                ConnectConfig::default()
            } else {
                config.parse_json().unwrap_or_default()
            };
            let _ = ctx.provide_service(SERVICE)?;
            let _ = ctx.subscribe(TOPIC_SWEEP)?;
            let _ = ctx.subscribe(TOPIC_ROUTES_UPDATED)?;
            let host: Arc<dyn Host> = Arc::new(ContextHost {
                ctx,
                session_updates: self.session_updates.clone(),
            });
            let state = build_mounted_state(
                Arc::clone(&host),
                cfg,
                Arc::clone(&self.runner),
                self.discovery_deps.clone(),
            )?;
            let _ = state.ops.resume(Arc::clone(&host)).await;
            maybe_refresh_on_startup(host.as_ref(), &state.discovery).await;
            schedule_sweep(host.as_ref()).await;
            settings::register(host.as_ref()).await;
            *self.mounted.lock().unwrap_or_else(|err| err.into_inner()) = Some(state);
            Ok(())
        })
    }

    fn unmount<'a>(&'a self) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let taken = self
                .mounted
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .take();
            if let Some(state) = taken {
                settings::unregister(state.host.as_ref()).await;
                cancel_timers(state.host.as_ref()).await;
                state.ops.stop();
                state.tunnel.stop();
            }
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
            if service != SERVICE {
                return Err(KernelError::ServiceNotFound(service.to_owned()));
            }
            let value = request_json(&input)?;
            if matches!(method, "render_ui" | "ui_action") {
                return self.invoke_ui(&self.ui_parts()?, method, value).await;
            }
            let handles = self.all_handles()?;
            let notify_host = Arc::clone(&handles.host);
            let out = dispatch_service(handles, method, value)
                .await
                .map_err(connect_to_kernel)?;
            if MUTATING.contains(&method) {
                settings::notify(notify_host.as_ref()).await;
            }
            Payload::json(&out)
        })
    }

    fn on_event<'a>(
        &'a self,
        topic: &'a str,
        _data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            if topic == TOPIC_ROUTES_UPDATED {
                let _ = self.route_updates.send(());
                return Ok(());
            }
            if topic != TOPIC_SWEEP {
                return Ok(());
            }
            let Ok(handles) = self.all_handles() else {
                return Ok(());
            };
            let _ = store::prune_expired(handles.host.as_ref(), handles.host.now_secs()).await;
            schedule_sweep(handles.host.as_ref()).await;
            Ok(())
        })
    }
}

fn build_mounted_state(
    host: Arc<dyn Host>,
    cfg: ConnectConfig,
    runner: Arc<dyn TunnelRunner>,
    discovery_deps: DiscoveryDeps,
) -> Result<MountedState, KernelError> {
    let data_dir = resolve_data_dir(&cfg);
    let files = Arc::new(ConnectFiles::open(&data_dir).map_err(connect_to_kernel)?);
    let routes = Arc::new(Mutex::new(cfg.routes.clone()));
    let tunnel = Arc::new(TunnelSupervisor::start(TunnelContext {
        files: Arc::clone(&files),
        host: Arc::clone(&host),
        runner,
        app_port: cfg.app_port,
        enabled: !cfg.no_tunnel,
        routes: Arc::clone(&routes),
        backoff_base_ms: 1_000,
    }));
    let discovery = Arc::new(RouteDiscovery::new(RouteDiscoveryConfig {
        files: Arc::clone(&files),
        configured_routes: cfg.routes,
        bind_host: cfg.bind_host,
        app_port: cfg.app_port,
        deps: discovery_deps,
        routes: Arc::clone(&routes),
        tunnel: Arc::clone(&tunnel),
    }));
    let ops = Arc::new(
        LinkOperations::new(
            Arc::clone(&files),
            cfg.app_port,
            cfg.poll_interval_ms,
            Arc::clone(&tunnel),
            Arc::clone(&routes),
        )
        .with_discovery(Arc::clone(&discovery)),
    );
    let sessions = Arc::new(SessionManager::new(
        files,
        cfg.static_token,
        Arc::clone(&routes),
    ));
    Ok(MountedState {
        host,
        ops,
        sessions,
        discovery,
        tunnel,
        routes,
        relay: cfg.relay.filter(|relay| !relay.trim().is_empty()),
    })
}

async fn maybe_refresh_on_startup(host: &dyn Host, discovery: &RouteDiscovery) {
    let linked = store::get_link(host)
        .await
        .ok()
        .flatten()
        .is_some_and(|l| l.linked);
    let ts_enabled = store::get_settings(host)
        .await
        .ok()
        .is_some_and(|s| s.tailscale_serve_enabled);
    if linked || ts_enabled {
        let _ = discovery.refresh(host).await;
    }
}

async fn dispatch_service(
    handles: DispatchHandles,
    method: &str,
    input: Value,
) -> Result<Value, ConnectError> {
    let DispatchHandles {
        host,
        ops,
        sessions,
        discovery,
    } = handles;
    match method {
        "start_link" => to_value(&ops.start_link(host, parse_or_default(input)?).await?),
        "cancel_link" => {
            ops.cancel_link(host.as_ref()).await?;
            Ok(json!({ "ok": true }))
        }
        "unlink" => {
            ops.unlink(host.as_ref()).await?;
            Ok(json!({ "ok": true }))
        }
        "status" => to_value(&ops.status(host.as_ref()).await?),
        "list_sessions" => to_value(&sessions.list_sessions(host.as_ref()).await?),
        "revoke_session" => {
            let req: RevokeSessionReq = parse_input(input)?;
            sessions
                .revoke_session(host.as_ref(), &req.session_id)
                .await?;
            Ok(json!({ "ok": true }))
        }
        "list_devices" => to_value(&sessions.list_devices(host.as_ref()).await?),
        "approve_device" => {
            let req: ApproveDeviceReq = parse_input(input)?;
            to_value(&sessions.approve_device(host.as_ref(), req).await?)
        }
        "revoke_device" => {
            let req: RevokeDeviceReq = parse_input(input)?;
            sessions.revoke_device(host.as_ref(), req).await?;
            Ok(json!({ "ok": true }))
        }
        "set_settings" => dispatch_set_settings(host.as_ref(), &sessions, &discovery, input).await,
        "get_routes" => dispatch_routes(host.as_ref(), &sessions, None, &input).await,
        "refresh_routes" => {
            dispatch_routes(host.as_ref(), &sessions, Some(&discovery), &input).await
        }
        _ => Err(ConnectError::http(
            404,
            "unknown_method",
            format!("unknown method '{method}'"),
        )),
    }
}

async fn dispatch_set_settings(
    host: &dyn Host,
    sessions: &SessionManager,
    discovery: &RouteDiscovery,
    input: Value,
) -> Result<Value, ConnectError> {
    let req: SetSettingsReq = parse_or_default(input)?;
    let prev = store::get_settings(host).await?;
    let updated = sessions.set_settings(host, req).await?;
    discovery
        .handle_settings_change(host, &prev, &updated)
        .await?;
    to_value(&updated)
}

async fn dispatch_routes(
    host: &dyn Host,
    sessions: &SessionManager,
    discovery: Option<&RouteDiscovery>,
    input: &Value,
) -> Result<Value, ConnectError> {
    if let Some(disc) = discovery {
        let _ = disc.refresh(host).await?;
    }
    let origin = input
        .get("origin")
        .and_then(Value::as_str)
        .unwrap_or_default();
    to_value(&sessions.get_routes(host, origin, None).await?)
}

async fn schedule_sweep(host: &dyn Host) {
    let req = ScheduleTimerReq {
        timer_id: Some(SWEEP_TIMER_ID.to_owned()),
        delay_ms: SWEEP_INTERVAL_MS,
        topic: TOPIC_SWEEP.to_owned(),
        payload: json!({}),
        owner_plugin_id: ID.to_owned(),
    };
    if let Ok(val) = encode(&req) {
        let _ = host.call(services::TIMER, "schedule", val).await;
    }
}

async fn cancel_timers(host: &dyn Host) {
    let req = CancelOwnerTimersReq {
        owner_plugin_id: ID.to_owned(),
    };
    if let Ok(val) = encode(&req) {
        let _ = host.call(services::TIMER, "cancel_owner", val).await;
    }
}

fn resolve_data_dir(cfg: &ConnectConfig) -> PathBuf {
    if let Some(ref dir) = cfg.data_dir
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    std::env::temp_dir().join("dynacho-connect")
}

fn parse_input<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, ConnectError> {
    decode(value).map_err(|err| ConnectError::http(400, "bad_request", err.message))
}

fn parse_or_default<T: serde::de::DeserializeOwned + Default>(
    value: Value,
) -> Result<T, ConnectError> {
    if value.is_null() {
        return Ok(T::default());
    }
    parse_input(value)
}

fn to_value<T: serde::Serialize>(val: &T) -> Result<Value, ConnectError> {
    encode(val).map_err(|err| ConnectError::InvalidState(err.message))
}

fn request_json(payload: &Payload) -> Result<Value, KernelError> {
    if payload.body.is_empty() {
        return Ok(Value::Null);
    }
    payload.parse_json()
}

fn response_json(payload: &Payload) -> Result<Value, HostError> {
    if payload.body.is_empty() {
        return Ok(Value::Null);
    }
    payload.parse_json().map_err(host_error)
}

fn host_error(error: KernelError) -> HostError {
    match error {
        KernelError::ServiceNotFound(svc) => {
            HostError::new("service_not_found", format!("service '{svc}' not found"))
        }
        KernelError::Plugin { code, message } => HostError::new(code, message),
        other => HostError::new("kernel", other.to_string()),
    }
}

fn host_to_kernel(error: HostError) -> KernelError {
    KernelError::plugin(error.code, error.message)
}

fn connect_to_kernel(error: ConnectError) -> KernelError {
    KernelError::plugin(error.error_code(), error.to_string())
}
