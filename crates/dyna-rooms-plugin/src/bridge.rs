use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;
use axum::{Json, Router};
use dyna_room::types::SessionState;
use nacho_contracts::agent::PreModelPayload;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::api::RoomsState;
use crate::host::{Host, HostError, decode, encode};
use crate::store;
use crate::tools::{self, ToolTarget};
use crate::wake;

const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const HANDLER_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) struct BridgeHandle {
    pub addr: SocketAddr,
    _shutdown: oneshot::Sender<()>,
}

pub(crate) struct BridgeHttpReq {
    pub method: String,
    pub path: String,
    pub auth_header: Option<String>,
    pub body: Vec<u8>,
}

pub(crate) struct BridgeHttpRes {
    pub status: u16,
    pub body: Value,
}

struct BridgeState<H> {
    state: Arc<RoomsState>,
    host: Arc<H>,
}

impl<H> Clone for BridgeState<H> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            host: Arc::clone(&self.host),
        }
    }
}

#[derive(Deserialize)]
struct BridgeToolReq {
    tool_name: String,
    #[serde(default)]
    arguments: Value,
}

pub(crate) async fn spawn_bridge<H: Host + 'static>(
    bind_addr: &str,
    state: Arc<RoomsState>,
    host: Arc<H>,
) -> Result<BridgeHandle, HostError> {
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|err| HostError::new("bridge_bind", err.to_string()))?;
    let addr = listener
        .local_addr()
        .map_err(|err| HostError::new("bridge_addr", err.to_string()))?;
    let app = Router::new()
        .route("/bridge/tool", post(tool_route::<H>))
        .route("/bridge/pre_model", post(pre_model_route::<H>))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(BridgeState { state, host });
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });
    Ok(BridgeHandle { addr, _shutdown: tx })
}

async fn tool_route<H: Host + 'static>(
    State(ctx): State<BridgeState<H>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    dispatch_route(ctx, "/bridge/tool", headers, body).await
}

async fn pre_model_route<H: Host + 'static>(
    State(ctx): State<BridgeState<H>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    dispatch_route(ctx, "/bridge/pre_model", headers, body).await
}

async fn dispatch_route<H: Host + 'static>(
    ctx: BridgeState<H>,
    path: &str,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let auth_header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let req = BridgeHttpReq {
        method: "POST".to_owned(),
        path: path.to_owned(),
        auth_header,
        body: body.to_vec(),
    };
    match tokio::time::timeout(
        HANDLER_TIMEOUT,
        handle_bridge_request(&ctx.state, &*ctx.host, req),
    )
    .await
    {
        Ok(res) => {
            let status = StatusCode::from_u16(res.status)
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (status, Json(res.body))
        }
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({"code": "timeout", "error": "bridge request timed out"})),
        ),
    }
}

pub(crate) async fn handle_bridge_request<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: BridgeHttpReq,
) -> BridgeHttpRes {
    if req.method != "POST" {
        return BridgeHttpRes {
            status: 405,
            body: json!({"error": "method not allowed"}),
        };
    }
    let (room_id, session_id) = match authenticate_token(host, req.auth_header.as_deref()).await {
        Ok(ids) => ids,
        Err(err) => {
            return BridgeHttpRes {
                status: 401,
                body: json!({"code": err.code, "error": err.message}),
            };
        }
    };
    match req.path.as_str() {
        "/bridge/tool" => handle_tool(state, host, &room_id, &session_id, &req.body).await,
        "/bridge/pre_model" => handle_pre_model(state, host, &session_id, &req.body).await,
        _ => BridgeHttpRes {
            status: 404,
            body: json!({"error": "not found"}),
        },
    }
}

pub(crate) async fn authenticate_token<H: Host + ?Sized>(
    host: &H,
    auth_header: Option<&str>,
) -> Result<(String, String), HostError> {
    let raw = auth_header
        .and_then(|h| h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HostError::new("unauthorized", "missing bearer token"))?;
    let Some(token_v) = store::get_token(host, raw).await? else {
        return Err(HostError::new("unauthorized", "invalid bridge token"));
    };
    if token_v.value.revoked {
        return Err(HostError::new("unauthorized", "bridge token revoked"));
    }
    let Some(tree_v) = store::get_tree(host, &token_v.value.room_id).await? else {
        return Err(HostError::new("unauthorized", "room not found"));
    };
    let Some(sess) = tree_v.value.sessions.get(&token_v.value.session_id) else {
        return Err(HostError::new("unauthorized", "session not found"));
    };
    if sess.state == SessionState::Closed {
        return Err(HostError::new("unauthorized", "session is closed"));
    }
    Ok((token_v.value.room_id, token_v.value.session_id))
}

async fn handle_tool<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    body: &[u8],
) -> BridgeHttpRes {
    let parsed: Result<BridgeToolReq, _> = serde_json::from_slice(body);
    let Ok(req) = parsed else {
        return BridgeHttpRes {
            status: 400,
            body: json!({"error": "invalid tool request json"}),
        };
    };
    let target = ToolTarget {
        room_id,
        session_id,
        tool_name: &req.tool_name,
    };
    match tools::invoke_tool_for_session(state, host, target, req.arguments).await {
        Ok(res) => BridgeHttpRes {
            status: 200,
            body: encode(&res).unwrap_or(Value::Null),
        },
        Err(err) => BridgeHttpRes {
            status: 400,
            body: json!({"code": err.code, "error": err.message}),
        },
    }
}

async fn handle_pre_model<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    session_id: &str,
    body: &[u8],
) -> BridgeHttpRes {
    let value: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => {
            return BridgeHttpRes {
                status: 400,
                body: json!({"error": "invalid pre_model json"}),
            };
        }
    };
    let mut payload: PreModelPayload = match decode(value) {
        Ok(p) => p,
        Err(err) => {
            return BridgeHttpRes {
                status: 400,
                body: json!({"code": err.code, "error": err.message}),
            };
        }
    };
    payload.session_id = session_id.to_owned();
    match wake::on_pre_model_bridge(state, host, payload).await {
        Ok(res) => BridgeHttpRes {
            status: 200,
            body: encode(&res).unwrap_or(Value::Null),
        },
        Err(err) => BridgeHttpRes {
            status: 500,
            body: json!({"code": err.code, "error": err.message}),
        },
    }
}
