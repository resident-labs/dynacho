use std::borrow::Cow;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;
use axum::{Json, Router};
use dyna_session_contracts::{TOPIC_TOOL_DECLARATIONS, ToolDeclarations};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, ListToolsReq, ListToolsRes};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::boxed_mcp::{self, BoxedRuns, Grant, IssueReq, RunKey};
use crate::host::{Host, HostError, call_json, decode, encode};
use crate::manifest::TOOLS_SERVICE;
use crate::tool_telemetry::{Invocation, ToolCallTelemetry, ToolTelemetry};
use crate::vendor::AcpVendor;

const MAX_TELEMETRY_OUTPUT_BYTES: usize = 16 * 1024;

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

#[derive(Clone)]
pub(crate) struct SessionMcpAuth {
    pub bearer: String,
    pub vendor: Arc<dyn AcpVendor>,
    pub in_flight: Arc<AtomicUsize>,
    pub excluded_tools: Vec<String>,
    pub telemetry: Option<Arc<ToolTelemetry>>,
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
    pub(crate) boxed: BoxedRuns,
}

impl McpRegistry {
    pub(crate) fn issue_boxed(
        &self,
        base_url: &str,
        mut input: IssueReq,
    ) -> Result<Grant, HostError> {
        let sessions = self.sessions.read().unwrap_or_else(|err| err.into_inner());
        if let Some(auth) = sessions.get(&input.run.session_id) {
            input
                .excluded_tools
                .extend(auth.excluded_tools.iter().cloned());
        }
        self.boxed.issue(base_url, input)
    }

    pub(crate) fn insert(&self, session_id: String, auth: SessionMcpAuth) {
        self.sessions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id, auth);
    }

    pub(crate) fn remove(&self, session_id: &str) {
        let mut sessions = self.sessions.write().unwrap_or_else(|err| err.into_inner());
        sessions.remove(session_id);
        self.boxed.revoke_session(session_id);
    }

    fn get(&self, session_id: &str) -> Option<SessionMcpAuth> {
        self.sessions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
    }

    #[cfg(test)]
    pub(crate) fn session_telemetry(&self, session_id: &str) -> Option<Arc<ToolTelemetry>> {
        self.get(session_id)?.telemetry
    }

    pub(crate) fn reset_session_telemetry(&self, session_id: &str) -> Option<Arc<ToolTelemetry>> {
        let mut sessions = self.sessions.write().unwrap_or_else(|err| err.into_inner());
        let telemetry = sessions.get_mut(session_id)?.telemetry.as_mut()?;
        *telemetry = Arc::default();
        Some(Arc::clone(telemetry))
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
    if !addr.ip().is_loopback() {
        return Err(HostError::new(
            "mcp_bind",
            "ACP sandbox MCP must listen on loopback",
        ));
    }
    let app = Router::new()
        .route("/mcp/{sid}/sandbox", post(sandbox_route::<H>))
        .with_state(McpState { host, registry });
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
    let auth = authorize(&state.registry, &sid, &headers).map(Caller::Cli);
    handle_mcp(&*state.host, &sid, auth, body).await
}

pub(crate) fn boxed_router<H, F>(resolve: F) -> Router
where
    H: Host + 'static,
    F: Fn() -> Option<(Arc<H>, Arc<McpRegistry>)> + Send + Sync + 'static,
{
    Router::new()
        .route(boxed_mcp::ROUTE, post(boxed_route::<H, F>))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .with_state(Arc::new(resolve))
}

async fn boxed_route<H, F>(
    State(resolve): State<Arc<F>>,
    AxumPath((session_id, run_id)): AxumPath<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>)
where
    H: Host + 'static,
    F: Fn() -> Option<(Arc<H>, Arc<McpRegistry>)> + Send + Sync + 'static,
{
    let Some((host, registry)) = resolve() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "boxed_mcp_unavailable" })),
        );
    };
    let key = RunKey { session_id, run_id };
    let auth = bearer(&headers)
        .and_then(|token| registry.boxed.authorize(&key, token))
        .map(Caller::Boxed);
    handle_mcp(&*host, &key.session_id, auth, body).await
}

enum Caller {
    Cli(SessionMcpAuth),
    Boxed(Vec<String>),
}

impl Caller {
    fn excludes(&self, name: &str) -> bool {
        match self {
            Self::Cli(auth) => tool_is_excluded(name, &auth.excluded_tools),
            Self::Boxed(exclusions) => tool_is_excluded(name, exclusions),
        }
    }
}

async fn handle_mcp<H: Host + ?Sized>(
    host: &H,
    sid: &str,
    caller: Option<Caller>,
    body: Value,
) -> (StatusCode, Json<Value>) {
    let Some(caller) = caller else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        );
    };
    let _guard = match &caller {
        Caller::Cli(auth) => Some(InFlightGuard::enter(&auth.in_flight)),
        Caller::Boxed(_) => None,
    };
    let include_error_code = matches!(&caller, Caller::Boxed(_));
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let method = body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = body.get("params").cloned().unwrap_or(Value::Null);
    let result = dispatch_rpc(host, sid, caller, method, params).await;
    let reply = match result {
        Ok(val) => json!({ "jsonrpc": "2.0", "id": id, "result": val }),
        Err(err) => {
            let mut error = json!({ "code": -32000, "message": err.message });
            if include_error_code {
                error["data"] = json!({ "code": err.code });
            }
            json!({ "jsonrpc": "2.0", "id": id, "error": error })
        }
    };
    (StatusCode::OK, Json(reply))
}

fn authorize(registry: &McpRegistry, sid: &str, headers: &HeaderMap) -> Option<SessionMcpAuth> {
    let auth = registry.get(sid)?;
    constant_time_eq(bearer(headers)?.as_bytes(), auth.bearer.as_bytes()).then_some(auth)
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| {
            h.strip_prefix("Bearer ")
                .or_else(|| h.strip_prefix("bearer "))
        })
        .map(str::trim)
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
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
    caller: Caller,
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
        "tools/list" => sandbox_tools_list(host, sid, &caller).await,
        "tools/call" => sandbox_tools_call(host, sid, caller, params).await,
        "requests/status" if matches!(caller, Caller::Boxed(_)) => {
            boxed_mcp::request_status(host, sid, params).await
        }
        _ => Err(HostError::new(
            "method_not_found",
            format!("unknown MCP method {method}"),
        )),
    }
}

async fn sandbox_tools_list<H: Host + ?Sized>(
    host: &H,
    sid: &str,
    caller: &Caller,
) -> Result<Value, HostError> {
    let req = ListToolsReq {
        session_id: Some(sid.to_owned()),
        host_only: false,
    };
    let listed: ListToolsRes = call_json(host, TOOLS_SERVICE, "list_defs", &req).await?;
    let tools: Vec<ToolDef> = listed
        .tools
        .into_iter()
        .filter(|def| !caller.excludes(&def.name))
        .collect();
    let tools = match caller {
        Caller::Cli(_) => {
            let payload = ToolDeclarations {
                session_id: sid.to_owned(),
                tools,
            };
            let result = host
                .emit(TOPIC_TOOL_DECLARATIONS, encode(&payload)?)
                .await?;
            decode::<ToolDeclarations>(result)?.tools
        }
        Caller::Boxed(_) => tools,
    };
    Ok(json!({ "tools": tools.into_iter().map(mcp_tool_json).collect::<Vec<_>>() }))
}

async fn sandbox_tools_call<H: Host + ?Sized>(
    host: &H,
    sid: &str,
    caller: Caller,
    params: Value,
) -> Result<Value, HostError> {
    let mcp_started_at_ms = unix_ms();
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if name.is_empty() {
        return Err(HostError::new("invalid_params", "tool name is required"));
    }
    if caller.excludes(&name) {
        return Err(HostError::new(
            "tool_excluded",
            format!("tool '{name}' is excluded for this session"),
        ));
    }
    let raw_args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let (arguments, cli) = match caller {
        Caller::Cli(auth) => (auth.vendor.strip_tool_args(raw_args), Some(auth)),
        Caller::Boxed(_) => (raw_args, None),
    };
    let req = InvokeToolReq {
        session_id: sid.to_owned(),
        tool_name: name,
        arguments,
        host_only: false,
    };
    if cli.is_none() {
        boxed_mcp::authorize_call(host, &req).await?;
    }
    let pending = cli
        .as_ref()
        .and_then(|auth| auth.telemetry.as_ref())
        .and_then(|telemetry| {
            telemetry.begin(Invocation {
                name: req.tool_name.clone(),
                arguments: req.arguments.clone(),
            })
        });
    let started = Instant::now();
    let res: InvokeToolRes = call_json(host, TOOLS_SERVICE, "invoke", &req).await?;
    match cli {
        Some(auth) => Ok(cli_result(
            &auth,
            res,
            pending,
            (mcp_started_at_ms, started),
        )),
        None => encode(&res),
    }
}

fn cli_result(
    auth: &SessionMcpAuth,
    res: InvokeToolRes,
    pending: Option<Arc<OnceLock<ToolCallTelemetry>>>,
    (mcp_started_at_ms, started): (u64, Instant),
) -> Value {
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (reply, text) = mcp_tool_result(&res, auth.vendor.max_tool_result_bytes());
    if let Some(pending) = pending {
        let _ = pending.set(ToolCallTelemetry {
            ok: res.ok,
            output: (text.len() <= MAX_TELEMETRY_OUTPUT_BYTES).then(|| text.into_owned()),
            backend_used: res.backend_used,
            duration_ms,
            mcp_started_at_ms,
            mcp_finished_at_ms: unix_ms(),
        });
    }
    reply
}

fn unix_ms() -> u64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

fn mcp_tool_json(def: ToolDef) -> Value {
    json!({
        "name": def.name,
        "description": def.description,
        "inputSchema": def.parameters,
    })
}

fn mcp_tool_result(res: &InvokeToolRes, max_bytes: Option<usize>) -> (Value, Cow<'_, str>) {
    let text = if res.output.is_empty() {
        res.summary.as_str()
    } else {
        res.output.as_str()
    };
    let text = match max_bytes {
        Some(limit) if text.len() > limit => Cow::Owned(shorten_tool_result(text, limit)),
        _ => Cow::Borrowed(text),
    };
    let reply = json!({
        "content": [{ "type": "text", "text": text }],
        "isError": !res.ok,
    });
    (reply, text)
}

fn shorten_tool_result(text: &str, limit: usize) -> String {
    const NEWLINE_WINDOW: usize = 64;
    let total = text.len();
    let notice = |omitted| {
        format!(
            "\n[Tool output shortened: {total} bytes total; {omitted} bytes omitted. Ask for a narrower range or page.]\n"
        )
    };
    let longest_notice = notice(total);
    let Some(keep) = limit.checked_sub(longest_notice.len()) else {
        return longest_notice[..longest_notice.floor_char_boundary(limit)].to_owned();
    };
    let head_end = text.floor_char_boundary(keep / 2);
    let tail_start = text.ceil_char_boundary(total - keep.div_ceil(2));
    let head_window = text.ceil_char_boundary(head_end.saturating_sub(NEWLINE_WINDOW));
    let tail_window = text.floor_char_boundary((tail_start + NEWLINE_WINDOW).min(total));
    let head_end = text[head_window..head_end]
        .rfind('\n')
        .map_or(head_end, |at| head_window + at);
    let tail_start = text[tail_start..tail_window]
        .find('\n')
        .map_or(tail_start, |at| tail_start + at + 1);
    let notice = notice(tail_start - head_end);
    format!("{}{notice}{}", &text[..head_end], &text[tail_start..])
}

#[cfg(test)]
#[path = "tests/mcp_result.rs"]
mod result_tests;
