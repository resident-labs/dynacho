use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use nacho_kernel::{KernelError, Payload};
use serde_json::{Value, json};
use thiserror::Error;

use crate::boot::DynachoHost;
use crate::config::{ConfigError, validate_bind_security};
use crate::owner_bridge::OwnerBridgePlugin;

#[derive(Debug, Error)]
pub enum ServeError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("HTTP server error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone)]
struct OwnerHttpState {
    owner: Arc<OwnerBridgePlugin>,
    token: Option<Arc<String>>,
}

pub fn build_router(host: &DynachoHost, token: Option<String>) -> Router {
    let owner_state = OwnerHttpState {
        owner: Arc::clone(&host.owner),
        token: token.clone().map(Arc::new),
    };
    let owner_router = Router::new()
        .route("/owner/service/{service}/{method}", post(owner_call_service))
        .layer(axum::middleware::from_fn_with_state(
            owner_state.clone(),
            require_auth,
        ))
        .with_state(owner_state);
    nacho_host_local::build_router_with_token(host.kernel.clone(), Arc::clone(&host.rpc), token)
        .merge(owner_router)
}

pub async fn serve(
    addr: SocketAddr,
    host: DynachoHost,
    token: Option<String>,
) -> Result<(), ServeError> {
    serve_with_shutdown(addr, host, token, shutdown_signal()).await
}

pub async fn serve_with_shutdown<F>(
    addr: SocketAddr,
    host: DynachoHost,
    token: Option<String>,
    signal: F,
) -> Result<(), ServeError>
where
    F: Future<Output = ()> + Send + 'static,
{
    validate_bind_security(addr, token.as_deref())?;
    let router = build_router(&host, token);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let serve_result = axum::serve(listener, router)
        .with_graceful_shutdown(signal)
        .await;
    host.shutdown().await;
    serve_result?;
    Ok(())
}

async fn require_auth(
    State(state): State<OwnerHttpState>,
    request: Request,
    next: Next,
) -> Response {
    let Some(expected) = state.token.as_deref() else {
        return next.run(request).await;
    };
    if is_authorized(request.headers(), expected) {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response()
    }
}

fn is_authorized(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|header| header.strip_prefix("Bearer "))
        .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes()))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

async fn owner_call_service(
    State(state): State<OwnerHttpState>,
    Path((service, method)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let payload = match body_payload(&body) {
        Ok(payload) => payload,
        Err((status, msg)) => return (status, Json(json!({ "error": msg }))).into_response(),
    };
    payload_or_error(state.owner.call_service(&service, &method, payload).await)
}

fn body_payload(bytes: &Bytes) -> Result<Payload, (StatusCode, String)> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Payload::json(&Value::Null)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()));
    }
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|error| (StatusCode::BAD_REQUEST, error.to_string()))?;
    Payload::json(&value).map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}

fn payload_or_error(result: Result<Payload, KernelError>) -> Response {
    match result {
        Ok(payload) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, payload.content_type)
            .body(Body::from(payload.body))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Err(error) => kernel_error_response(&error),
    }
}

fn kernel_error_response(error: &KernelError) -> Response {
    let status = match error {
        KernelError::ServiceNotFound(_) | KernelError::PluginNotFound(_) => StatusCode::NOT_FOUND,
        KernelError::Plugin { code, .. } if code == "forbidden" => StatusCode::FORBIDDEN,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(json!({ "error": error.to_string() }))).into_response()
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        let terminate = async {
            if let Ok(mut stream) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                let _ = stream.recv().await;
            }
        };
        tokio::select! {
            () = ctrl_c => {}
            () = terminate => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
