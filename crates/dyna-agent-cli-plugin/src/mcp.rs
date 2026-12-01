use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;
use axum::{Json, Router};
use nacho_contracts::llm::ToolDef;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes, ListToolsRes};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::host::{Host, HostError, call_json, decode};
use crate::manifest::{PODMAN_SERVICE, TOOLS_SERVICE};
use crate::vendor::AcpVendor;

#[derive(Clone)]
pub(crate) struct SessionMcpAuth {
    pub bearer: String,
    pub boxed: bool,
    pub link_url: String,
    pub link_token: String,
    pub vendor: Arc<dyn AcpVendor>,
    pub in_flight: Arc<AtomicUsize>,
    pub dyna_tool_services: Arc<Mutex<HashMap<String, String>>>,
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
}

pub(crate) struct McpServerHandle {
    pub addr: SocketAddr,
    _shutdown: oneshot::Sender<()>,
}

struct McpState<H> {
    host: Arc<H>,
    registry: Arc<McpRegistry>,
    http: wreq::Client,
}

impl<H> Clone for McpState<H> {
    fn clone(&self) -> Self {
        Self {
            host: Arc::clone(&self.host),
            registry: Arc::clone(&self.registry),
            http: self.http.clone(),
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
    let http = wreq::Client::builder()
        .build()
        .map_err(|err| HostError::new("mcp_http", err.to_string()))?;
    let state = McpState {
        host,
        registry,
        http,
    };
    let app = Router::new()
        .route("/mcp/{sid}/box", post(box_route::<H>))
        .route("/mcp/{sid}/dyna", post(dyna_route::<H>))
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

async fn box_route<H: Host + 'static>(
    State(state): State<McpState<H>>,
    AxumPath(sid): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    handle_mcp(&state, &sid, "box", &headers, body).await
}

async fn dyna_route<H: Host + 'static>(
    State(state): State<McpState<H>>,
    AxumPath(sid): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    handle_mcp(&state, &sid, "dyna", &headers, body).await
}

async fn handle_mcp<H: Host + 'static>(
    state: &McpState<H>,
    sid: &str,
    channel: &str,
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
    let result = dispatch_rpc(state, sid, channel, &auth, (method, params)).await;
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
    (raw == auth.bearer).then_some(auth)
}

async fn dispatch_rpc<H: Host + 'static>(
    state: &McpState<H>,
    sid: &str,
    channel: &str,
    auth: &SessionMcpAuth,
    call: (&str, Value),
) -> Result<Value, HostError> {
    let (method, params) = call;
    match (channel, method) {
        (_, "initialize") => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": format!("dyna-{channel}"), "version": "0.1.0" },
        })),
        (_, "notifications/initialized") => Ok(json!({})),
        ("box", "tools/list") => box_tools_list(&*state.host, sid, auth).await,
        ("box", "tools/call") => box_tools_call(&*state.host, sid, auth, params).await,
        ("dyna", "tools/list") => dyna_tools_list(&state.http, auth).await,
        ("dyna", "tools/call") => dyna_tools_call(&state.http, auth, params).await,
        _ => Err(HostError::new("method_not_found", format!("unknown MCP method {method}"))),
    }
}

async fn box_tools_list<H: Host + ?Sized>(
    host: &H,
    sid: &str,
    auth: &SessionMcpAuth,
) -> Result<Value, HostError> {
    let listed: ListToolsRes = if auth.boxed {
        call_json(
            host,
            PODMAN_SERVICE,
            "box_call_service",
            &json!({
                "session_id": sid,
                "service": TOOLS_SERVICE,
                "method": "list_defs",
                "payload": Value::Null,
            }),
        )
        .await?
    } else {
        call_json(host, TOOLS_SERVICE, "list_defs", &Value::Null).await?
    };
    let dyna_names = auth
        .dyna_tool_services
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let tools: Vec<Value> = listed
        .tools
        .into_iter()
        .filter(|def| !dyna_names.contains_key(&def.name))
        .map(mcp_tool_json)
        .collect();
    Ok(json!({ "tools": tools }))
}

async fn box_tools_call<H: Host + ?Sized>(
    host: &H,
    sid: &str,
    auth: &SessionMcpAuth,
    params: Value,
) -> Result<Value, HostError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let raw_args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let req = InvokeToolReq {
        session_id: sid.to_owned(),
        tool_name: name,
        arguments: auth.vendor.strip_tool_args(raw_args),
    };
    let res: InvokeToolRes = if auth.boxed {
        call_json(
            host,
            PODMAN_SERVICE,
            "box_call_service",
            &json!({
                "session_id": sid,
                "service": TOOLS_SERVICE,
                "method": "invoke",
                "payload": req,
            }),
        )
        .await?
    } else {
        call_json(host, TOOLS_SERVICE, "invoke", &req).await?
    };
    Ok(mcp_tool_result(&res))
}

#[derive(Deserialize)]
struct LinkToolGroup {
    service: String,
    #[serde(default)]
    defs: Vec<ToolDef>,
}

async fn dyna_tools_list(http: &wreq::Client, auth: &SessionMcpAuth) -> Result<Value, HostError> {
    let groups = fetch_dyna_tool_groups(http, auth).await?;
    let mut tools = Vec::new();
    let mut map = auth
        .dyna_tool_services
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    map.clear();
    for group in groups {
        for def in group.defs {
            map.insert(def.name.clone(), group.service.clone());
            tools.push(mcp_tool_json(def));
        }
    }
    Ok(json!({ "tools": tools }))
}

async fn dyna_tools_call(
    http: &wreq::Client,
    auth: &SessionMcpAuth,
    params: Value,
) -> Result<Value, HostError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let service = resolve_dyna_tool_service(http, auth, &name).await?;
    let raw_args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let args = auth.vendor.strip_tool_args(raw_args);
    let body = json!({
        "service": service,
        "method": "link_tool",
        "payload": { "tool_name": name, "arguments": args },
    });
    let result = post_link_call(http, auth, &body).await?;
    let invoked: InvokeToolRes = decode(result)?;
    Ok(mcp_tool_result(&invoked))
}

async fn resolve_dyna_tool_service(
    http: &wreq::Client,
    auth: &SessionMcpAuth,
    tool_name: &str,
) -> Result<String, HostError> {
    if let Some(svc) = auth
        .dyna_tool_services
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(tool_name)
        .cloned()
    {
        return Ok(svc);
    }
    let _ = dyna_tools_list(http, auth).await?;
    auth.dyna_tool_services
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(tool_name)
        .cloned()
        .ok_or_else(|| HostError::new("unknown_tool", format!("unknown dyna tool '{tool_name}'")))
}

async fn fetch_dyna_tool_groups(
    http: &wreq::Client,
    auth: &SessionMcpAuth,
) -> Result<Vec<LinkToolGroup>, HostError> {
    let body = json!({ "service": "host", "method": "tools", "payload": Value::Null });
    let result = post_link_call(http, auth, &body).await?;
    decode(result)
}

async fn post_link_call(
    http: &wreq::Client,
    auth: &SessionMcpAuth,
    body: &Value,
) -> Result<Value, HostError> {
    let url = format!("{}/link/call", auth.link_url.trim_end_matches('/'));
    let bytes = serde_json::to_vec(body)
        .map_err(|err| HostError::new("link_encode", err.to_string()))?;
    let resp = http
        .request(wreq::Method::POST, &url)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {}", auth.link_token))
        .body(bytes)
        .send()
        .await
        .map_err(|err| HostError::new("link_http", err.to_string()))?;
    let payload: Value = serde_json::from_slice(
        &resp
            .bytes()
            .await
            .map_err(|err| HostError::new("link_http", err.to_string()))?,
    )
    .map_err(|err| HostError::new("link_decode", err.to_string()))?;
    if payload.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(payload.get("result").cloned().unwrap_or(Value::Null));
    }
    let code = payload
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("link_error");
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("link call failed");
    Err(HostError::new(code, message))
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
