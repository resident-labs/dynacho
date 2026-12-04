use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequestParts, MatchedPath, Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use nacho_kernel::{KernelError, Payload};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::AsyncReadExt;

use crate::boot::DynachoHost;
use crate::config::{ConfigError, validate_bind_security};
use crate::connect_http::{ConnectAuthorizer, cors_middleware, routes as connect_routes};
use crate::connect_page;
use crate::owner_bridge::OwnerBridgePlugin;

#[derive(Debug, Error)]
pub enum ServeError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("HTTP server error: {0}")]
    Io(#[from] std::io::Error),
}

const APP_FILE: &str = "nacho-app";
const CHUNK: usize = 64 * 1024;
const OFFICE_HTML: &[u8] = include_bytes!("../../../plugins/files/office-preview/web/dist/office.html");
pub(crate) const OFFICE_CSP: &str = "default-src 'none'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src blob: data:; font-src 'self' data:; connect-src 'none'; form-action 'none'; base-uri 'none'";

#[derive(Clone)]
struct OwnerHttpState {
    owner: Arc<OwnerBridgePlugin>,
    token: Option<Arc<String>>,
    app: Option<PathBuf>,
}

pub(crate) fn app_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join(APP_FILE))
}

pub fn build_router(host: &DynachoHost, token: Option<String>) -> Router {
    let owner_state = OwnerHttpState {
        owner: Arc::clone(&host.owner),
        token: token.clone().map(Arc::new),
        app: host.app_path.clone(),
    };
    let owner_router = Router::new()
        .route("/owner/service/{service}/{method}", post(owner_call_service))
        .route("/owner/app", get(owner_app))
        .route("/owner/app.sha256", get(owner_app_sha256))
        .layer(axum::middleware::from_fn_with_state(
            owner_state.clone(),
            require_auth,
        ))
        .with_state(owner_state);
    nacho_host_local::build_router_with_token(host.kernel.clone(), Arc::clone(&host.rpc), token)
        .layer(axum::middleware::from_fn(reject_boxed_mcp_control))
        .merge(owner_router)
        .merge(office_router())
}

async fn reject_boxed_mcp_control(request: Request, next: Next) -> Response {
    let service_route = request
        .extensions()
        .get::<MatchedPath>()
        .is_some_and(|path| path.as_str() == "/sessions/{session_id}/service/{service}/{method}");
    if !service_route {
        return next.run(request).await;
    }
    let (mut parts, body) = request.into_parts();
    match Path::<(String, String, String)>::from_request_parts(&mut parts, &()).await {
        Ok(Path((_, service, method)))
            if dyna_acp_providers::is_boxed_mcp_control(&service, &method) =>
        {
            StatusCode::FORBIDDEN.into_response()
        }
        Ok(_) => next.run(Request::from_parts(parts, body)).await,
        Err(error) => error.into_response(),
    }
}

pub fn build_connect_router(host: &DynachoHost) -> Router {
    let authorizer = Arc::new(ConnectAuthorizer::new(Arc::clone(&host.connect)));
    crate::connect_browser::routes(host, Arc::clone(&authorizer))
        .merge(crate::connect_ws::routes(host, Arc::clone(&authorizer)))
        .merge(connect_routes(authorizer))
        .merge(connect_page::router())
        .merge(office_router())
        .layer(axum::middleware::from_fn(connect_page::index_middleware))
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&host.connect),
            cors_middleware,
        ))
}

fn office_router() -> Router {
    Router::new().route("/dyna/office.html", get(office_html))
}

async fn office_html() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CONTENT_SECURITY_POLICY, OFFICE_CSP),
        ],
        OFFICE_HTML,
    )
        .into_response()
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
    let serve_result = match (host.connect_port, host.git_bind) {
        (None, None) => axum::serve(listener, router)
            .with_graceful_shutdown(signal)
            .await,
        _ => serve_multi(listener, router, &host, signal).await,
    };
    host.shutdown().await;
    serve_result?;
    Ok(())
}

async fn serve_multi<F>(
    listener: tokio::net::TcpListener,
    router: Router,
    host: &DynachoHost,
    signal: F,
) -> Result<(), std::io::Error>
where
    F: Future<Output = ()> + Send + 'static,
{
    let connect_listener = match host.connect_port {
        Some(port) => Some(tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?),
        None => None,
    };
    let git_listener = match host.git_bind {
        Some(addr) => Some(tokio::net::TcpListener::bind(addr).await?),
        None => None,
    };
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        signal.await;
        let _ = tx.send(true);
    });
    let rx_main = rx.clone();
    let rx_connect = rx.clone();
    let main_srv = axum::serve(listener, router).with_graceful_shutdown(wait_shutdown(rx_main));
    let connect_srv = async move {
        match connect_listener {
            Some(l) => axum::serve(l, build_connect_router(host))
                .with_graceful_shutdown(wait_shutdown(rx_connect))
                .await,
            None => Ok(()),
        }
    };
    let git_srv = async move {
        match git_listener {
            Some(l) => {
                axum::serve(l, build_box_router(host))
                    .with_graceful_shutdown(wait_shutdown(rx))
                    .await
            }
            None => Ok(()),
        }
    };
    let (main_res, connect_res, git_res) = tokio::join!(main_srv, connect_srv, git_srv);
    main_res?;
    connect_res?;
    git_res
}

fn build_box_router(host: &DynachoHost) -> Router {
    let git = crate::git_http::build_git_router(Arc::clone(&host.owner));
    match &host.boxed_mcp {
        Some(boxed_mcp) => git.merge(boxed_mcp.clone()),
        None => git,
    }
}

async fn wait_shutdown(mut rx: tokio::sync::watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    let _ = rx.changed().await;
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

async fn owner_app(State(state): State<OwnerHttpState>) -> Response {
    let Some(path) = existing_app(&state) else {
        return app_missing();
    };
    let file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(_) => return app_missing(),
    };
    let stream = futures_util::stream::try_unfold(file, |mut file| async move {
        let mut buf = vec![0_u8; CHUNK];
        let read = file.read(&mut buf).await?;
        buf.truncate(read);
        Ok::<_, std::io::Error>((read > 0).then_some((buf, file)))
    });
    (
        [(header::CONTENT_TYPE, "application/octet-stream")],
        Body::from_stream(stream),
    )
        .into_response()
}

async fn owner_app_sha256(State(state): State<OwnerHttpState>) -> Response {
    let Some(path) = existing_app(&state) else {
        return app_missing();
    };
    let digest = match sha256_of(&path).await {
        Ok(digest) => digest,
        Err(_) => return app_missing(),
    };
    ([(header::CONTENT_TYPE, "text/plain")], digest).into_response()
}

fn existing_app(state: &OwnerHttpState) -> Option<PathBuf> {
    state
        .app
        .as_deref()
        .filter(|path| path.is_file())
        .map(ToOwned::to_owned)
}

async fn sha256_of(path: &std::path::Path) -> std::io::Result<String> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; CHUNK];
    loop {
        let read = file.read(&mut buf).await?;
        if read == 0 {
            return Ok(format!("{:x}", hasher.finalize()));
        }
        hasher.update(&buf[..read]);
    }
}

fn app_missing() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "app_missing" })),
    )
        .into_response()
}

async fn owner_call_service(
    State(state): State<OwnerHttpState>,
    Path((service, method)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    if dyna_acp_providers::is_boxed_mcp_control(&service, &method) {
        return StatusCode::FORBIDDEN.into_response();
    }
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

#[cfg(test)]
#[path = "http_boxed_tests.rs"]
mod boxed_tests;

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
