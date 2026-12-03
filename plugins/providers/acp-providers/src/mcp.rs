use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;
use axum::{Json, Router};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::tools::{
    GetSessionToolModeReq, InvokeToolReq, InvokeToolRes, ListToolsRes, SessionToolModeRes,
    ToolMode,
};
use sandbox_contracts::{
    METHOD_SANDBOX_INVOKE_TOOL, METHOD_SANDBOX_LIST_TOOLS, SandboxListToolsReq,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::host::{Host, HostError, call_json};
use crate::manifest::TOOLS_SERVICE;
use crate::vendor::AcpVendor;

pub(crate) fn allowed_mcp_server_names(mcp_servers: &[Value]) -> Vec<String> {
    let mut names = Vec::new();
    for spec in mcp_servers {
        if let Some(name) = spec.get("name").and_then(Value::as_str).map(str::trim)
            && !name.is_empty()
            && !names.iter().any(|existing| existing == name)
        {
            names.push(name.to_owned());
        }
    }
    if names.is_empty() {
        names.push("sandbox".to_owned());
    }
    names
}

const LOCAL_WORKSPACE_BUILTINS: [&str; 7] = [
    "read_file",
    "write_file",
    "edit_file",
    "list_files",
    "search_files",
    "run_command",
    "code_exec",
];

#[derive(Clone, Debug)]
pub(crate) enum ToolRoutes {
    HostOnly,
    Split { host_tools: HashSet<String> },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ToolCallTelemetry {
    pub name: String,
    pub backend_used: Option<String>,
    pub duration_ms: u64,
    pub mcp_setup_ms: u64,
    pub backend_ms: u64,
    pub started_at_ms: u64,
    pub finished_at_ms: u64,
    pub in_flight: usize,
    pub target: Option<String>,
}

struct TelemetryTimer {
    mcp_started: Instant,
    backend_started: Instant,
    started_at_ms: u64,
    in_flight: usize,
}

impl TelemetryTimer {
    fn start(in_flight: &AtomicUsize) -> Self {
        let now = Instant::now();
        Self {
            mcp_started: now,
            backend_started: now,
            started_at_ms: now_epoch_ms(),
            in_flight: in_flight.load(Ordering::SeqCst),
        }
    }

    fn mark_backend_start(&mut self) {
        self.backend_started = Instant::now();
    }

    fn finish(self, name: String, target: &str, backend_used: Option<String>) -> ToolCallTelemetry {
        let mcp_setup_ms = u64::try_from(
            self.backend_started
                .saturating_duration_since(self.mcp_started)
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        ToolCallTelemetry {
            name,
            backend_used,
            duration_ms: elapsed_ms(self.mcp_started),
            mcp_setup_ms,
            backend_ms: elapsed_ms(self.backend_started),
            started_at_ms: self.started_at_ms,
            finished_at_ms: now_epoch_ms(),
            in_flight: self.in_flight,
            target: Some(target.to_owned()),
        }
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[derive(Clone)]
pub(crate) struct SessionMcpAuth {
    pub bearer: String,
    pub sandbox_service: Option<String>,
    pub vendor: Arc<dyn AcpVendor>,
    pub in_flight: Arc<AtomicUsize>,
    pub excluded_tools: Vec<String>,
    pub routes: Arc<RwLock<Option<ToolRoutes>>>,
    pub telemetry: Arc<Mutex<VecDeque<ToolCallTelemetry>>>,
}

pub(crate) async fn discover_extra_mcp_tools(mcp_servers: &[Value]) -> Vec<String> {
    let Ok(client) = wreq::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
    else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for spec in mcp_servers {
        for name in fetch_server_tool_names(&client, spec).await {
            if !names.iter().any(|existing| existing == &name) {
                names.push(name);
            }
        }
    }
    names
}

async fn fetch_server_tool_names(client: &wreq::Client, spec: &Value) -> Vec<String> {
    let Some(url) = extra_loopback_http_url(spec) else {
        return Vec::new();
    };
    let Ok(payload) = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {},
    })) else {
        return Vec::new();
    };
    let mut req = client
        .post(url)
        .header("content-type", "application/json")
        .body(payload);
    if let Some(headers) = spec.get("headers").and_then(Value::as_array) {
        for entry in headers {
            if let (Some(k), Some(v)) = (
                entry.get("name").and_then(Value::as_str),
                entry.get("value").and_then(Value::as_str),
            ) {
                req = req.header(k, v);
            }
        }
    }
    let Ok(resp) = req.send().await else {
        return Vec::new();
    };
    let Ok(bytes) = resp.bytes().await else {
        return Vec::new();
    };
    let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    body.get("result")
        .and_then(|r| r.get("tools"))
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::trim))
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn extra_loopback_http_url(spec: &Value) -> Option<&str> {
    let name = spec.get("name").and_then(Value::as_str).map(str::trim)?;
    if name.is_empty() || name == "sandbox" {
        return None;
    }
    if spec.get("type").and_then(Value::as_str) != Some("http") {
        return None;
    }
    let url = spec.get("url").and_then(Value::as_str).map(str::trim)?;
    let is_loopback = url.starts_with("http://127.0.0.1:")
        || url.starts_with("http://localhost:")
        || url.starts_with("http://[::1]:");
    is_loopback.then_some(url)
}

fn tool_is_excluded(name: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(prefix) = trimmed.strip_suffix('*') {
            name.starts_with(prefix)
        } else {
            name == trimmed
        }
    })
}

#[derive(Default)]
pub(crate) struct McpRegistry {
    sessions: RwLock<HashMap<String, SessionMcpAuth>>,
}

impl McpRegistry {
    pub(crate) fn insert(&self, session_id: String, auth: SessionMcpAuth) {
        self.sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id, auth);
    }

    pub(crate) fn remove(&self, session_id: &str) {
        self.sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    fn get(&self, session_id: &str) -> Option<SessionMcpAuth> {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
    }

    pub(crate) fn session_telemetry(
        &self,
        session_id: &str,
    ) -> Option<Arc<Mutex<VecDeque<ToolCallTelemetry>>>> {
        self.get(session_id).map(|auth| Arc::clone(&auth.telemetry))
    }

    pub(crate) fn reset_session_telemetry(
        &self,
        session_id: &str,
    ) -> Option<Arc<Mutex<VecDeque<ToolCallTelemetry>>>> {
        let queue = self.session_telemetry(session_id)?;
        queue.lock().unwrap_or_else(|e| e.into_inner()).clear();
        Some(queue)
    }
}

pub(crate) struct McpServerHandle {
    pub addr: SocketAddr,
    _shutdown: oneshot::Sender<()>,
}

struct McpState<H> {
    host: Arc<H>,
    registry: Arc<McpRegistry>,
}

impl<H> Clone for McpState<H> {
    fn clone(&self) -> Self {
        Self {
            host: Arc::clone(&self.host),
            registry: Arc::clone(&self.registry),
        }
    }
}

struct InFlightGuard(Arc<AtomicUsize>);

impl InFlightGuard {
    fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(counter))
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) async fn spawn_server<H: Host + 'static>(
    bind_addr: &str,
    host: Arc<H>,
    registry: Arc<McpRegistry>,
) -> Result<McpServerHandle, HostError> {
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|err| HostError::new("mcp_bind", err.to_string()))?;
    let addr = listener
        .local_addr()
        .map_err(|err| HostError::new("mcp_addr", err.to_string()))?;
    let state = McpState { host, registry };
    let app = Router::new()
        .route("/mcp/{sid}/sandbox", post(sandbox_route::<H>))
        .with_state(state);
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    Ok(McpServerHandle {
        addr,
        _shutdown: tx,
    })
}

async fn sandbox_route<H: Host + 'static>(
    State(state): State<McpState<H>>,
    AxumPath(sid): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    handle_mcp(&state, &sid, &headers, body).await
}

async fn handle_mcp<H: Host + 'static>(
    state: &McpState<H>,
    sid: &str,
    headers: &HeaderMap,
    body: Value,
) -> (StatusCode, Json<Value>) {
    let Some(auth) = authorize(&state.registry, sid, headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        );
    };
    let _guard = InFlightGuard::enter(&auth.in_flight);
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let method = body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = body.get("params").cloned().unwrap_or(Value::Null);
    let result = dispatch_rpc(&*state.host, sid, &auth, method, params).await;
    match result {
        Ok(val) => (StatusCode::OK, Json(json!({ "jsonrpc": "2.0", "id": id, "result": val }))),
        Err(err) => (
            StatusCode::OK,
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32000, "message": err.message },
            })),
        ),
    }
}

fn authorize(registry: &McpRegistry, sid: &str, headers: &HeaderMap) -> Option<SessionMcpAuth> {
    let auth = registry.get(sid)?;
    let raw = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")))
        .map(str::trim)?;
    constant_time_eq(raw.as_bytes(), auth.bearer.as_bytes()).then_some(auth)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn dispatch_rpc<H: Host + ?Sized>(
    host: &H,
    sid: &str,
    auth: &SessionMcpAuth,
    method: &str,
    params: Value,
) -> Result<Value, HostError> {
    match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "nacho-sandbox", "version": "0.1.0" },
        })),
        "notifications/initialized" | "ping" => Ok(json!({})),
        "tools/list" => sandbox_tools_list(host, sid, auth).await,
        "tools/call" => sandbox_tools_call(host, sid, auth, params).await,
        _ => Err(HostError::new(
            "method_not_found",
            format!("unknown MCP method {method}"),
        )),
    }
}

async fn sandbox_tools_list<H: Host + ?Sized>(
    host: &H,
    sid: &str,
    auth: &SessionMcpAuth,
) -> Result<Value, HostError> {
    let defs = list_and_cache_tools(host, sid, auth).await?;
    let tools: Vec<Value> = defs.into_iter().map(mcp_tool_json).collect();
    Ok(json!({ "tools": tools }))
}

async fn sandbox_tools_call<H: Host + ?Sized>(
    host: &H,
    sid: &str,
    auth: &SessionMcpAuth,
    params: Value,
) -> Result<Value, HostError> {
    let mut timer = TelemetryTimer::start(&auth.in_flight);
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if name.is_empty() {
        return Err(HostError::new("invalid_params", "tool name is required"));
    }
    if tool_is_excluded(&name, &auth.excluded_tools) {
        return Err(HostError::new(
            "tool_excluded",
            format!("tool '{name}' is excluded for this session"),
        ));
    }
    let mode = session_tool_mode(host, sid).await?;
    if !mode.allows_tool(&name) {
        return Err(HostError::new(
            "tool_disabled",
            format!("tool '{name}' is disabled in {} tool mode", mode.as_str()),
        ));
    }
    let raw_args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let req = InvokeToolReq {
        session_id: sid.to_owned(),
        tool_name: name.clone(),
        arguments: auth.vendor.strip_tool_args(raw_args),
        host_only: false,
    };
    let target = resolve_call_target(host, sid, auth, &name).await?;
    let target_label = if target.is_some() { "sandbox" } else { "host" };
    timer.mark_backend_start();
    let res: InvokeToolRes = match target {
        Some(service) => call_json(host, &service, METHOD_SANDBOX_INVOKE_TOOL, &req).await?,
        None => call_json(host, TOOLS_SERVICE, "invoke", &req).await?,
    };
    let entry = timer.finish(name, target_label, res.backend_used.clone());
    auth.telemetry
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(entry);
    Ok(mcp_tool_result(&res))
}

async fn list_and_cache_tools<H: Host + ?Sized>(
    host: &H,
    sid: &str,
    auth: &SessionMcpAuth,
) -> Result<Vec<ToolDef>, HostError> {
    let mode = session_tool_mode(host, sid).await?;
    let Some(service) = auth.sandbox_service.as_deref() else {
        let listed: ListToolsRes =
            call_json(host, TOOLS_SERVICE, "list_defs", &Value::Null).await?;
        set_routes(auth, ToolRoutes::HostOnly);
        return Ok(filter_tools(listed.tools, &auth.excluded_tools, mode));
    };
    match call_json::<_, _, ListToolsRes>(
        host,
        service,
        METHOD_SANDBOX_LIST_TOOLS,
        &SandboxListToolsReq {
            session_id: sid.to_owned(),
        },
    )
    .await
    {
        Ok(sandbox_listed) => {
            let host_listed = fetch_host_tools(host).await?;
            let (mut merged, host_names) = merge_sandbox_and_host_tools(
                sandbox_listed.tools,
                host_listed.tools,
                &auth.excluded_tools,
            );
            merged.retain(|def| mode.allows_tool(&def.name));
            set_routes(auth, ToolRoutes::Split { host_tools: host_names });
            Ok(merged)
        }
        Err(err) if is_unsupported_sandbox(&err) => {
            let listed: ListToolsRes =
                call_json(host, TOOLS_SERVICE, "list_defs", &Value::Null).await?;
            set_routes(auth, ToolRoutes::HostOnly);
            Ok(filter_tools(listed.tools, &auth.excluded_tools, mode))
        }
        Err(err) => Err(err),
    }
}

async fn session_tool_mode<H: Host + ?Sized>(
    host: &H,
    sid: &str,
) -> Result<ToolMode, HostError> {
    let req = GetSessionToolModeReq {
        session_id: sid.to_owned(),
    };
    match call_json::<_, _, SessionToolModeRes>(
        host,
        TOOLS_SERVICE,
        "get_session_tool_mode",
        &req,
    )
    .await
    {
        Ok(res) => Ok(res.mode),
        Err(err) if is_unsupported_sandbox(&err) => Ok(ToolMode::All),
        Err(err) => Err(err),
    }
}

async fn fetch_host_tools<H: Host + ?Sized>(host: &H) -> Result<ListToolsRes, HostError> {
    match call_json(
        host,
        TOOLS_SERVICE,
        "list_defs",
        &json!({ "host_only": true }),
    )
    .await
    {
        Ok(listed) => Ok(listed),
        Err(err) if err.code == "service_not_found" => Ok(ListToolsRes::default()),
        Err(err) => Err(err),
    }
}

async fn resolve_call_target<H: Host + ?Sized>(
    host: &H,
    sid: &str,
    auth: &SessionMcpAuth,
    tool_name: &str,
) -> Result<Option<String>, HostError> {
    let Some(service) = auth.sandbox_service.as_deref() else {
        return Ok(None);
    };
    let routes = match get_routes(auth) {
        Some(existing) => existing,
        None => {
            let _ = list_and_cache_tools(host, sid, auth).await?;
            get_routes(auth).unwrap_or(ToolRoutes::HostOnly)
        }
    };
    match routes {
        ToolRoutes::HostOnly => Ok(None),
        ToolRoutes::Split { host_tools } if host_tools.contains(tool_name) => Ok(None),
        ToolRoutes::Split { .. } => Ok(Some(service.to_owned())),
    }
}

fn merge_sandbox_and_host_tools(
    sandbox_tools: Vec<ToolDef>,
    host_tools: Vec<ToolDef>,
    excluded: &[String],
) -> (Vec<ToolDef>, HashSet<String>) {
    let mut merged = Vec::new();
    let mut seen = HashSet::new();
    for def in sandbox_tools {
        if !tool_is_excluded(&def.name, excluded) && seen.insert(def.name.clone()) {
            merged.push(def);
        }
    }
    let mut host_names = HashSet::new();
    for def in host_tools {
        if !tool_is_excluded(&def.name, excluded)
            && !is_local_workspace_builtin(&def.name)
            && seen.insert(def.name.clone())
        {
            host_names.insert(def.name.clone());
            merged.push(def);
        }
    }
    (merged, host_names)
}

fn filter_tools(tools: Vec<ToolDef>, excluded: &[String], mode: ToolMode) -> Vec<ToolDef> {
    tools
        .into_iter()
        .filter(|def| !tool_is_excluded(&def.name, excluded) && mode.allows_tool(&def.name))
        .collect()
}

fn is_local_workspace_builtin(name: &str) -> bool {
    LOCAL_WORKSPACE_BUILTINS.contains(&name)
}

fn is_unsupported_sandbox(err: &HostError) -> bool {
    matches!(err.code.as_str(), "unknown_method" | "service_not_found")
}

fn get_routes(auth: &SessionMcpAuth) -> Option<ToolRoutes> {
    auth.routes
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn set_routes(auth: &SessionMcpAuth, routes: ToolRoutes) {
    *auth.routes.write().unwrap_or_else(|e| e.into_inner()) = Some(routes);
}

fn mcp_tool_json(def: ToolDef) -> Value {
    json!({
        "name": def.name,
        "description": def.description,
        "inputSchema": def.parameters,
    })
}

fn mcp_tool_result(res: &InvokeToolRes) -> Value {
    let text = if res.output.is_empty() {
        res.summary.clone()
    } else {
        res.output.clone()
    };
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": !res.ok,
    })
}
