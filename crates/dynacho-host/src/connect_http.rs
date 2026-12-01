use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use dyna_connect::{
    AuthCredentials, AuthOutcome, ConnectError, ConnectSession, DynaConnectNativePlugin,
    ExchangeOutcome, ExchangeReq, HandoffReq, RenewReq,
};
use serde_json::{Value, json};

const FUNNEL_HEADER: &str = "tailscale-funnel-request";
const FORWARDED_PROTO_HEADER: &str = "x-forwarded-proto";
const DPOP_HEADER: &str = "dpop";
const HOST_COOKIE_NAME: &str = "__Host-dyna_connect";
const LOCAL_COOKIE_NAME: &str = "dyna_connect";
const CORS_ALLOW_HEADERS: &str = "Authorization, DPoP, Content-Type, X-Dyna, X-File-Name, X-Scope-Id";
const CORS_ALLOW_METHODS: &str = "GET, POST, OPTIONS";

pub struct ConnectAuthorizer {
    connect: Arc<DynaConnectNativePlugin>,
}

enum DetailedAuth {
    Session(Box<ConnectSession>),
    StaticToken,
    Deny { status: StatusCode, body: Value },
}

impl ConnectAuthorizer {
    pub fn new(connect: Arc<DynaConnectNativePlugin>) -> Self {
        Self { connect }
    }

    async fn authorize_detailed(
        &self,
        method: &Method,
        headers: &HeaderMap,
        uri: &Uri,
    ) -> DetailedAuth {
        if is_tailscale_funnel(headers) {
            return DetailedAuth::Deny {
                status: StatusCode::FORBIDDEN,
                body: json!({ "error": "funnel_blocked" }),
            };
        }
        let creds = build_credentials(method, headers, uri);
        match self.connect.authenticate(creds).await {
            Ok(AuthOutcome::Session(session)) => DetailedAuth::Session(session),
            Ok(AuthOutcome::StaticToken) => DetailedAuth::StaticToken,
            Ok(AuthOutcome::Forbidden(_)) => DetailedAuth::Deny {
                status: StatusCode::FORBIDDEN,
                body: json!({ "error": "funnel_blocked" }),
            },
            Ok(AuthOutcome::Expired) => DetailedAuth::Deny {
                status: StatusCode::UNAUTHORIZED,
                body: json!({ "error": "session_expired", "code": "renew" }),
            },
            Ok(AuthOutcome::Ended) => DetailedAuth::Deny {
                status: StatusCode::UNAUTHORIZED,
                body: json!({ "error": "session_ended", "code": "connect-ended" }),
            },
            Ok(AuthOutcome::Unauthorized) | Err(_) => DetailedAuth::Deny {
                status: StatusCode::UNAUTHORIZED,
                body: json!({ "error": "unauthorized" }),
            },
        }
    }
    pub(crate) async fn authorize(
        &self,
        method: &Method,
        headers: &HeaderMap,
        uri: &Uri,
    ) -> ConnectAuthDecision {
        match self.authorize_detailed(method, headers, uri).await {
            DetailedAuth::Session(_) | DetailedAuth::StaticToken => ConnectAuthDecision::Allow,
            DetailedAuth::Deny { status, body } => ConnectAuthDecision::Deny { status, body },
        }
    }
}

pub(crate) enum ConnectAuthDecision {
    Allow,
    Deny { status: StatusCode, body: Value },
}

#[derive(Clone)]
pub(crate) struct ConnectAuthLayerState {
    authorizer: Arc<ConnectAuthorizer>,
    bearer_header: HeaderValue,
}

impl ConnectAuthLayerState {
    pub(crate) fn new(authorizer: Arc<ConnectAuthorizer>, ephemeral_token: &str) -> Self {
        let bearer_header = HeaderValue::from_str(&format!("Bearer {ephemeral_token}"))
            .unwrap_or_else(|_| HeaderValue::from_static("Bearer invalid"));
        Self {
            authorizer,
            bearer_header,
        }
    }
}

pub(crate) fn generate_ephemeral_token() -> String {
    if let Ok(token) = dyna_connect::crypto::random_b64url(32) {
        return token;
    }
    fallback_ephemeral_token()
}

fn fallback_ephemeral_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seed = format!("{}:{nanos}:{seq}", std::process::id());
    dyna_connect::crypto::sha256_b64url(seed.as_bytes())
}

pub(crate) async fn connect_auth_middleware(
    State(state): State<ConnectAuthLayerState>,
    mut request: Request,
    next: Next,
) -> Response {
    if matches!(*request.method(), Method::GET | Method::HEAD)
        && (request.uri().path().starts_with("/web/")
            || request.uri().path() == "/dyna/office.html"
            || request.uri().path().starts_with("/dyna/office/"))
    {
        return next.run(request).await;
    }
    if request.uri().path() == "/ws" && has_non_empty_ticket(request.uri()) {
        request.headers_mut().remove(header::AUTHORIZATION);
        return next.run(request).await;
    }
    match state
        .authorizer
        .authorize(request.method(), request.headers(), request.uri())
        .await
    {
        ConnectAuthDecision::Allow => {
            request
                .headers_mut()
                .insert(header::AUTHORIZATION, state.bearer_header.clone());
            next.run(request).await
        }
        ConnectAuthDecision::Deny { status, body } => (status, Json(body)).into_response(),
    }
}

fn has_non_empty_ticket(uri: &Uri) -> bool {
    extract_query_param(uri, "ticket").is_some()
}

pub fn routes(authorizer: Arc<ConnectAuthorizer>) -> Router {
    Router::new()
        .route("/connect/v1/hello", get(handle_hello))
        .route("/connect/v1/mint", post(handle_mint))
        .route("/connect/v1/revoke", post(handle_revoke))
        .route("/api/connect/session", post(handle_exchange))
        .route("/api/connect/renew", post(handle_renew))
        .route("/api/connect/routes", get(handle_routes))
        .route("/api/connect/handoff", post(handle_handoff))
        .route("/api/connect/logout", post(handle_logout))
        .with_state(authorizer)
}

pub async fn cors_middleware(
    State(connect): State<Arc<DynaConnectNativePlugin>>,
    request: Request,
    next: Next,
) -> Response {
    if is_tailscale_funnel(request.headers()) {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "funnel_blocked" })),
        )
            .into_response();
    }
    let origin = header_str(request.headers(), header::ORIGIN.as_str()).map(ToOwned::to_owned);
    if *request.method() == Method::OPTIONS {
        let mut response = StatusCode::NO_CONTENT.into_response();
        apply_cors_headers(&connect, origin.as_deref(), response.headers_mut()).await;
        return response;
    }
    let mut response = next.run(request).await;
    if let Some(orig) = origin.as_deref() {
        apply_cors_headers(&connect, Some(orig), response.headers_mut()).await;
    }
    response
}

async fn apply_cors_headers(
    connect: &DynaConnectNativePlugin,
    origin: Option<&str>,
    headers: &mut HeaderMap,
) {
    if !headers.contains_key(header::VARY) {
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    let Some(origin) = origin else {
        return;
    };
    if headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN) {
        return;
    }
    if !connect.is_verified_origin(origin).await {
        return;
    }
    if let Ok(val) = HeaderValue::from_str(origin) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(CORS_ALLOW_HEADERS),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static(CORS_ALLOW_METHODS),
        );
    }
}

async fn handle_hello(
    State(auth): State<Arc<ConnectAuthorizer>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let origin = derive_origin(&headers, &uri);
    let nonce = extract_query_param(&uri, "nonce").unwrap_or_default();
    match auth.connect.hello(&origin, nonce).await {
        Ok(res) => (
            StatusCode::OK,
            [
                (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            Json(res),
        )
            .into_response(),
        Err(err) => connect_error_response(&err),
    }
}

async fn handle_mint(
    State(auth): State<Arc<ConnectAuthorizer>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let origin = derive_origin(&headers, &uri);
    let Ok(status) = auth.connect.status().await else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "not_found" })),
        )
            .into_response();
    };
    if !status.linked || status.app.as_deref() != Some(origin.as_str()) {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "not_found" })),
        )
            .into_response();
    }
    let Ok(raw) = std::str::from_utf8(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid_utf8" })),
        )
            .into_response();
    };
    match auth.connect.mint(&origin, raw).await {
        Ok(res) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(res),
        )
            .into_response(),
        Err(err) => connect_error_response(&err),
    }
}

async fn handle_revoke(State(auth): State<Arc<ConnectAuthorizer>>, body: Bytes) -> Response {
    let Ok(raw) = std::str::from_utf8(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid_utf8" })),
        )
            .into_response();
    };
    match auth.connect.revoke(raw).await {
        Ok(res) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(res),
        )
            .into_response(),
        Err(err) => connect_error_response(&err),
    }
}

async fn handle_exchange(
    State(auth): State<Arc<ConnectAuthorizer>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let origin = derive_origin(&headers, &uri);
    let mut req: ExchangeReq = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "bad_request" })),
            )
                .into_response();
        }
    };
    if req
        .device_label
        .as_deref()
        .is_none_or(|label| label.trim().is_empty())
    {
        let ua = header_str(&headers, header::USER_AGENT.as_str()).unwrap_or_default();
        req.device_label =
            Some(dyna_connect::user_agent::device_name_from_user_agent(ua));
    }
    match auth.connect.exchange(&origin, req).await {
        Ok(ExchangeOutcome::Issued(res)) => {
            let cookie = is_same_origin(&headers, &origin).then(|| {
                build_set_cookie(&res.cookie_name, &res.access_token, res.cookie_max_age)
            });
            let mut response = (
                StatusCode::OK,
                [(header::CACHE_CONTROL, "no-store")],
                Json(res),
            )
                .into_response();
            if let Some(cookie) = cookie
                && let Ok(val) = HeaderValue::from_str(&cookie)
            {
                response.headers_mut().append(header::SET_COOKIE, val);
            }
            response
        }
        Ok(ExchangeOutcome::ApprovalPending(res)) => (
            StatusCode::FORBIDDEN,
            [(header::CACHE_CONTROL, "no-store")],
            Json(res),
        )
            .into_response(),
        Err(err) => connect_error_response(&err),
    }
}

async fn handle_renew(
    State(auth): State<Arc<ConnectAuthorizer>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let origin = derive_origin(&headers, &uri);
    let creds = build_credentials(&Method::POST, &headers, &uri);
    let session = match auth.connect.find_session_for_renew(&creds).await {
        Ok(Some(session)) => session,
        Ok(None) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "session_ended", "code": "connect-ended" })),
            )
                .into_response();
        }
        Err(err) => return connect_error_response(&err),
    };
    let Some(proof) = extract_renew_proof(&body, creds.dpop.as_deref()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing_proof" })),
        )
            .into_response();
    };
    match auth.connect.renew(&origin, &session, &proof).await {
        Ok(res) => {
            let cookie = is_same_origin(&headers, &origin).then(|| {
                build_set_cookie(&res.cookie_name, &res.access_token, res.cookie_max_age)
            });
            let mut response = (
                StatusCode::OK,
                [(header::CACHE_CONTROL, "no-store")],
                Json(res),
            )
                .into_response();
            if let Some(cookie) = cookie
                && let Ok(val) = HeaderValue::from_str(&cookie)
            {
                response.headers_mut().append(header::SET_COOKIE, val);
            }
            response
        }
        Err(err) => connect_error_response(&err),
    }
}

async fn handle_routes(
    State(auth): State<Arc<ConnectAuthorizer>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let origin = derive_origin(&headers, &uri);
    let session = match auth.authorize_detailed(&Method::GET, &headers, &uri).await {
        DetailedAuth::Session(session) => Some(session),
        DetailedAuth::StaticToken => None,
        DetailedAuth::Deny { status, body } => return (status, Json(body)).into_response(),
    };
    match auth.connect.routes(&origin, session.as_deref()).await {
        Ok(res) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(res),
        )
            .into_response(),
        Err(err) => connect_error_response(&err),
    }
}

async fn handle_handoff(
    State(auth): State<Arc<ConnectAuthorizer>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let origin = derive_origin(&headers, &uri);
    let used_dpop = header_str(&headers, header::AUTHORIZATION.as_str())
        .is_some_and(|value| value.starts_with("DPoP "));
    let dpop_hdr = header_str(&headers, DPOP_HEADER).map(ToOwned::to_owned);
    let session = match auth
        .authorize_detailed(&Method::POST, &headers, &uri)
        .await
    {
        DetailedAuth::Session(session) => session,
        DetailedAuth::StaticToken => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "session_required" })),
            )
                .into_response();
        }
        DetailedAuth::Deny { status, body } => return (status, Json(body)).into_response(),
    };
    let req: HandoffReq = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "bad_request" })),
            )
                .into_response();
        }
    };
    let reuse_header_proof = used_dpop
        && (req.proof.trim().is_empty() || dpop_hdr.as_deref() == Some(req.proof.as_str()));
    let result = if reuse_header_proof {
        auth.connect.issue_handoff(&origin, &session, req.target).await
    } else {
        auth.connect.handoff(&origin, &session, req).await
    };
    match result {
        Ok(res) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(res),
        )
            .into_response(),
        Err(err) => connect_error_response(&err),
    }
}

async fn handle_logout(
    State(auth): State<Arc<ConnectAuthorizer>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    match auth
        .authorize_detailed(&Method::POST, &headers, &uri)
        .await
    {
        DetailedAuth::Session(session) => {
            let _ = auth.connect.logout(&session.id).await;
        }
        DetailedAuth::StaticToken => {}
        DetailedAuth::Deny { status, body } => return (status, Json(body)).into_response(),
    }
    let mut response = (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "ok": true })),
    )
        .into_response();
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "__Host-dyna_connect=; Path=/; Max-Age=0; HttpOnly; Secure; SameSite=Strict",
        ),
    );
    response.headers_mut().append(
        header::SET_COOKIE,
        HeaderValue::from_static("dyna_connect=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict"),
    );
    response
}

fn build_credentials(method: &Method, headers: &HeaderMap, uri: &Uri) -> AuthCredentials {
    let origin = derive_origin(headers, uri);
    let url = format!("{origin}{}", uri.path());
    AuthCredentials {
        method: method.as_str().to_owned(),
        url,
        origin,
        authorization: header_str(headers, header::AUTHORIZATION.as_str()).map(ToOwned::to_owned),
        dpop: header_str(headers, DPOP_HEADER).map(ToOwned::to_owned),
        cookie: extract_session_cookie(headers),
        tailscale_funnel: is_tailscale_funnel(headers),
    }
}

fn is_tailscale_funnel(headers: &HeaderMap) -> bool {
    headers.contains_key(FUNNEL_HEADER)
}

fn derive_origin(headers: &HeaderMap, uri: &Uri) -> String {
    let host = header_str(headers, header::HOST.as_str())
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .or_else(|| uri.authority().map(axum::http::uri::Authority::as_str))
        .unwrap_or("127.0.0.1");
    let scheme = derive_scheme(headers, host);
    format!("{scheme}://{host}")
}

fn derive_scheme(headers: &HeaderMap, host: &str) -> &'static str {
    if let Some(proto) = header_str(headers, FORWARDED_PROTO_HEADER) {
        let first = proto.split(',').next().unwrap_or("").trim();
        if first.eq_ignore_ascii_case("https") {
            return "https";
        }
        if first.eq_ignore_ascii_case("http") {
            return "http";
        }
    }
    if has_cookie(headers, HOST_COOKIE_NAME) || !is_loopback_host(host) {
        return "https";
    }
    "http"
}

fn is_loopback_host(host: &str) -> bool {
    let name = strip_host_port(host);
    name.eq_ignore_ascii_case("localhost")
        || name.to_ascii_lowercase().ends_with(".localhost")
        || name == "127.0.0.1"
        || name == "::1"
        || name == "[::1]"
}

fn strip_host_port(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(host);
    }
    host.split(':').next().unwrap_or(host)
}

fn has_cookie(headers: &HeaderMap, name: &str) -> bool {
    extract_named_cookie(headers, name).is_some()
}

fn extract_session_cookie(headers: &HeaderMap) -> Option<String> {
    extract_named_cookie(headers, HOST_COOKIE_NAME)
        .or_else(|| extract_named_cookie(headers, LOCAL_COOKIE_NAME))
}

fn extract_named_cookie(headers: &HeaderMap, target: &str) -> Option<String> {
    for raw in headers.get_all(header::COOKIE) {
        let Ok(text) = raw.to_str() else {
            continue;
        };
        for pair in text.split(';') {
            let Some((name, value)) = pair.split_once('=') else {
                continue;
            };
            if name.trim() == target {
                let val = value.trim();
                if !val.is_empty() {
                    return Some(val.to_owned());
                }
            }
        }
    }
    None
}

fn is_same_origin(headers: &HeaderMap, origin: &str) -> bool {
    match header_str(headers, header::ORIGIN.as_str()) {
        None => true,
        Some(req_origin) => req_origin.trim() == origin,
    }
}

fn build_set_cookie(name: &str, token: &str, max_age: i64) -> String {
    let age = max_age.max(0);
    if name == HOST_COOKIE_NAME {
        format!("{name}={token}; Path=/; Max-Age={age}; HttpOnly; Secure; SameSite=Strict")
    } else {
        format!("{name}={token}; Path=/; Max-Age={age}; HttpOnly; SameSite=Strict")
    }
}

fn extract_renew_proof(body: &Bytes, dpop_header: Option<&str>) -> Option<String> {
    if !body.iter().all(u8::is_ascii_whitespace)
        && let Ok(req) = serde_json::from_slice::<RenewReq>(body)
        && !req.proof.trim().is_empty()
    {
        return Some(req.proof);
    }
    dpop_header
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(ToOwned::to_owned)
}

fn extract_query_param<'a>(uri: &'a Uri, name: &str) -> Option<&'a str> {
    uri.query()?
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, value)| *key == name && !value.is_empty())
        .map(|(_, value)| value)
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn connect_error_response(error: &ConnectError) -> Response {
    let status = StatusCode::from_u16(error.status_code()).unwrap_or(StatusCode::BAD_GATEWAY);
    let body = json!({
        "error": error.error_code(),
        "message": error.to_string(),
    });
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}
