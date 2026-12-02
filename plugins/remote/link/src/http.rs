use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::api;
use crate::host::{Host, HostError, encode};
use crate::manifest::SERVICE;
use crate::models::{LinkCallReq, LinkEnvelope};
use crate::store;

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
const HANDLER_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) struct LinkServerHandle {
    pub addr: SocketAddr,
    _shutdown: oneshot::Sender<()>,
}

pub(crate) async fn spawn_server<H: Host + 'static>(
    bind_addr: &str,
    host: Arc<H>,
) -> Result<LinkServerHandle, HostError> {
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|err| HostError::new("link_bind", err.to_string()))?;
    let addr = listener
        .local_addr()
        .map_err(|err| HostError::new("link_addr", err.to_string()))?;
    let app = Router::new()
        .route("/link/health", get(health_route))
        .route("/link/call", post(call_route::<H>))
        .route("/link/mcp", post(mcp_route::<H>))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(host);
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    Ok(LinkServerHandle {
        addr,
        _shutdown: tx,
    })
}

async fn health_route() -> (StatusCode, Json<Value>) {
    (StatusCode::OK, Json(json!({ "ok": true })))
}

async fn mcp_route<H: Host + 'static>(
    State(host): State<Arc<H>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let token = match authenticate_bearer(&*host, auth.as_deref()).await {
        Ok(tok) => tok,
        Err(_) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "unauthorized" })),
            );
        }
    };
    let reply = match tokio::time::timeout(
        HANDLER_TIMEOUT,
        crate::mcp::handle_mcp_rpc(&*host, &token, body),
    )
    .await
    {
        Ok(val) => val,
        Err(_) => json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": { "code": -32000, "message": "link MCP request timed out" },
        }),
    };
    (StatusCode::OK, Json(reply))
}

async fn call_route<H: Host + 'static>(
    State(host): State<Arc<H>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    match tokio::time::timeout(
        HANDLER_TIMEOUT,
        handle_link_call(&*host, auth.as_deref(), &body),
    )
    .await
    {
        Ok((code, payload)) => {
            let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (status, Json(payload))
        }
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({
                "ok": false,
                "code": "timeout",
                "message": "link request timed out"
            })),
        ),
    }
}

pub(crate) async fn handle_link_call<H: Host + ?Sized>(
    host: &H,
    auth_header: Option<&str>,
    body: &[u8],
) -> (u16, Value) {
    let token = match authenticate_bearer(host, auth_header).await {
        Ok(tok) => tok,
        Err(err) => return error_response(401, &err.code, &err.message),
    };
    let req: LinkCallReq = match serde_json::from_slice(body) {
        Ok(parsed) => parsed,
        Err(err) => return error_response(400, "invalid_request", &err.to_string()),
    };
    if req.service == api::HOST {
        return match api::host_route(host, &token, &req.method, req.payload, req.applied).await {
            Ok(result) => (200, json!({ "ok": true, "result": result })),
            Err(err) => error_response(status_for_error(&err.code), &err.code, &err.message),
        };
    }
    if let Err(err) = check_allowlist(host, &req.service, &req.method).await {
        return error_response(403, &err.code, &err.message);
    }
    let envelope = LinkEnvelope {
        session_id: token.session_id,
        room_id: token.room_id,
        payload: req.payload,
    };
    let encoded = match encode(&envelope) {
        Ok(v) => v,
        Err(err) => return error_response(500, &err.code, &err.message),
    };
    match host.call(&req.service, &req.method, encoded).await {
        Ok(result) => (200, json!({ "ok": true, "result": result })),
        Err(err) => error_response(status_for_error(&err.code), &err.code, &err.message),
    }
}

async fn authenticate_bearer<H: Host + ?Sized>(
    host: &H,
    auth_header: Option<&str>,
) -> Result<crate::models::TokenRecord, HostError> {
    let raw = auth_header
        .and_then(|h| h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HostError::new("unauthorized", "missing bearer token"))?;
    let Some(token) = store::get_token_by_raw(host, raw).await? else {
        return Err(HostError::new("unauthorized", "invalid link token"));
    };
    if token.revoked {
        return Err(HostError::new("unauthorized", "link token revoked"));
    }
    Ok(token)
}

async fn check_allowlist<H: Host + ?Sized>(
    host: &H,
    service: &str,
    method: &str,
) -> Result<(), HostError> {
    if service == SERVICE {
        return Err(HostError::new("forbidden", "service.dyna_link is not callable via link"));
    }
    let Some(rec) = store::get_allow(host, service).await? else {
        return Err(HostError::new(
            "forbidden",
            format!("service '{service}' is not allowlisted"),
        ));
    };
    if !rec.methods.iter().any(|m| m == method) {
        return Err(HostError::new(
            "forbidden",
            format!("method '{service}.{method}' is not allowlisted"),
        ));
    }
    Ok(())
}

fn status_for_error(code: &str) -> u16 {
    match code {
        "unauthorized" => 401,
        "forbidden" => 403,
        "timeout" => 504,
        "invalid_request"
        | "invalid_input"
        | "not_found"
        | "session_closed"
        | "decode"
        | "tree_error"
        | "chain_refusal" => 400,
        _ => 500,
    }
}

fn error_response(status: u16, code: &str, message: &str) -> (u16, Value) {
    (
        status,
        json!({
            "ok": false,
            "code": code,
            "message": message
        }),
    )
}
