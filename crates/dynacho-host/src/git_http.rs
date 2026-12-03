use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use dyna_github_core::git_http::{
    frame_receive_pack_refusal, parse_receive_pack_commands, valid_path_part,
};
use nacho_kernel::Payload;
use serde::Deserialize;
use serde_json::json;

use crate::owner_bridge::OwnerBridgePlugin;

const GITHUB_SERVICE: &str = "service.dyna_github";
const MAX_REQUEST_BODY_BYTES: usize = 128 * 1024 * 1024;
const WWW_AUTH_BASIC: &str = "Basic realm=\"dynacho-git\"";

#[derive(Clone)]
struct GitHttpState {
    owner: Arc<OwnerBridgePlugin>,
    client: wreq::Client,
    upstream_override: Option<Arc<String>>,
}

#[derive(Debug, Default, Deserialize)]
struct InfoRefsQuery {
    #[serde(default)]
    service: String,
}

#[derive(Debug, Deserialize)]
struct AuthorizeRes {
    status: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    github_token: Option<String>,
    #[serde(default)]
    upstream: Option<String>,
}

pub fn build_git_router(owner: Arc<OwnerBridgePlugin>) -> Router {
    build_git_router_with_upstream(owner, None)
}

pub fn build_git_router_with_upstream(
    owner: Arc<OwnerBridgePlugin>,
    upstream_override: Option<String>,
) -> Router {
    let state = GitHttpState {
        owner,
        client: wreq::Client::new(),
        upstream_override: upstream_override.map(Arc::new),
    };
    Router::new()
        .route("/git/{owner}/{repo_git}/info/refs", get(handle_info_refs))
        .route(
            "/git/{owner}/{repo_git}/git-upload-pack",
            post(handle_upload_pack),
        )
        .route(
            "/git/{owner}/{repo_git}/git-receive-pack",
            post(handle_receive_pack),
        )
        .with_state(state)
}

async fn handle_info_refs(
    State(state): State<GitHttpState>,
    Path((owner, repo_git)): Path<(String, String)>,
    Query(query): Query<InfoRefsQuery>,
    headers: HeaderMap,
) -> Response {
    if !matches!(
        query.service.as_str(),
        "git-upload-pack" | "git-receive-pack"
    ) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(repo) = parse_repo(&owner, &repo_git) else {
        return (StatusCode::BAD_REQUEST, "invalid repository path").into_response();
    };
    let Some(token) = extract_session_token(&headers) else {
        return unauthorized("missing session git token");
    };
    let auth = match authorize(&state, &token, &repo, "read", &[]).await {
        Ok(auth) => auth,
        Err(resp) => return resp,
    };
    let Some((upstream, gh_token)) = allow_credentials(&state, auth) else {
        return (StatusCode::SERVICE_UNAVAILABLE, "repository access unavailable").into_response();
    };
    let url = format!("{upstream}/{repo}.git/info/refs?service={}", query.service);
    proxy_request(&state.client, wreq::Method::GET, &url, &headers, &gh_token, None).await
}

async fn handle_upload_pack(
    State(state): State<GitHttpState>,
    Path((owner, repo_git)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(repo) = parse_repo(&owner, &repo_git) else {
        return (StatusCode::BAD_REQUEST, "invalid repository path").into_response();
    };
    let Some(token) = extract_session_token(&headers) else {
        return unauthorized("missing session git token");
    };
    let auth = match authorize(&state, &token, &repo, "read", &[]).await {
        Ok(auth) => auth,
        Err(resp) => return resp,
    };
    let Some((upstream, gh_token)) = allow_credentials(&state, auth) else {
        return (StatusCode::SERVICE_UNAVAILABLE, "repository access unavailable").into_response();
    };
    let bytes = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => return (StatusCode::BAD_REQUEST, "invalid upload-pack body").into_response(),
    };
    let url = format!("{upstream}/{repo}.git/git-upload-pack");
    proxy_request(
        &state.client,
        wreq::Method::POST,
        &url,
        &headers,
        &gh_token,
        Some(bytes.to_vec()),
    )
    .await
}

async fn handle_receive_pack(
    State(state): State<GitHttpState>,
    Path((owner, repo_git)): Path<(String, String)>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(repo) = parse_repo(&owner, &repo_git) else {
        return (StatusCode::BAD_REQUEST, "invalid repository path").into_response();
    };
    if let Some(enc) = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        && !enc.is_empty()
        && !enc.eq_ignore_ascii_case("identity")
    {
        return (StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported content encoding").into_response();
    }
    let Some(token) = extract_session_token(&headers) else {
        return unauthorized("missing session git token");
    };
    let bytes = match to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => return (StatusCode::BAD_REQUEST, "invalid receive-pack body").into_response(),
    };
    let parsed = match parse_receive_pack_commands(&bytes) {
        Ok(p) => p,
        Err(_) => {
            return (StatusCode::BAD_REQUEST, "invalid receive-pack commands").into_response();
        }
    };
    let auth = match authorize(&state, &token, &repo, "push", &parsed.refs).await {
        Ok(auth) => auth,
        Err(resp) => return resp,
    };
    if auth.status == "deny_push" {
        let reason = auth
            .reason
            .as_deref()
            .unwrap_or("push refused by branch policy");
        let report = frame_receive_pack_refusal(&parsed.refs, reason, parsed.sideband);
        return (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                "application/x-git-receive-pack-result",
            )],
            report,
        )
            .into_response();
    }
    let Some((upstream, gh_token)) = allow_credentials(&state, auth) else {
        return (StatusCode::SERVICE_UNAVAILABLE, "repository access unavailable").into_response();
    };
    let url = format!("{upstream}/{repo}.git/git-receive-pack");
    proxy_request(
        &state.client,
        wreq::Method::POST,
        &url,
        &headers,
        &gh_token,
        Some(bytes.to_vec()),
    )
    .await
}

fn parse_repo(owner: &str, repo_git: &str) -> Option<String> {
    let repo = repo_git.strip_suffix(".git")?;
    if !valid_path_part(owner) || !valid_path_part(repo) {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn extract_session_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    if let Some(bearer) = raw.strip_prefix("Bearer ").map(str::trim) {
        return (!bearer.is_empty()).then(|| bearer.to_owned());
    }
    let b64 = raw.strip_prefix("Basic ")?.trim();
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .ok()?;
    let pair = String::from_utf8(decoded).ok()?;
    let (_, password) = pair.split_once(':')?;
    let trimmed = password.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

async fn authorize(
    state: &GitHttpState,
    token: &str,
    repo: &str,
    op: &str,
    refs: &[String],
) -> Result<AuthorizeRes, Response> {
    let payload = Payload::json(&json!({
        "token": token,
        "repo": repo,
        "op": op,
        "refs": refs,
    }))
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())?;
    let raw = state
        .owner
        .call_service(GITHUB_SERVICE, "authorize_git_http", payload)
        .await
        .map_err(|_| {
            (StatusCode::SERVICE_UNAVAILABLE, "repository access unavailable").into_response()
        })?;
    let res: AuthorizeRes = raw.parse_json().map_err(|_| {
        (StatusCode::INTERNAL_SERVER_ERROR, "invalid authorization response").into_response()
    })?;
    match res.status.as_str() {
        "allow" | "deny_push" => Ok(res),
        "unauthorized" => Err(unauthorized(
            res.reason.as_deref().unwrap_or("unauthorized"),
        )),
        "forbidden" => Err((
            StatusCode::FORBIDDEN,
            res.reason.unwrap_or_else(|| "forbidden".to_owned()),
        )
            .into_response()),
        _ => Err((StatusCode::SERVICE_UNAVAILABLE, "repository access unavailable").into_response()),
    }
}

fn allow_credentials(state: &GitHttpState, auth: AuthorizeRes) -> Option<(String, String)> {
    let gh_token = auth.github_token.filter(|t| !t.is_empty())?;
    let upstream = state
        .upstream_override
        .as_deref()
        .cloned()
        .or(auth.upstream)
        .unwrap_or_else(|| "https://github.com".to_owned());
    Some((upstream.trim_end_matches('/').to_owned(), gh_token))
}

async fn proxy_request(
    client: &wreq::Client,
    method: wreq::Method,
    url: &str,
    in_headers: &HeaderMap,
    gh_token: &str,
    body: Option<Vec<u8>>,
) -> Response {
    let basic = base64::engine::general_purpose::STANDARD
        .encode(format!("x-access-token:{gh_token}"));
    let mut req = client
        .request(method, url)
        .header("authorization", format!("Basic {basic}"));
    for name in ["content-type", "git-protocol", "accept", "accept-encoding"] {
        if let Some(val) = in_headers.get(name).and_then(|v| v.to_str().ok()) {
            req = req.header(name, val);
        }
    }
    if let Some(bytes) = body {
        req = req.body(bytes);
    }
    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(err) => {
            let msg = err.to_string().replace(gh_token, "[redacted]");
            return (StatusCode::BAD_GATEWAY, format!("upstream git failed: {msg}")).into_response();
        }
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    for (name, val) in resp.headers() {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "content-type" | "cache-control" | "pragma" | "expires" | "content-encoding"
        ) && let Ok(v) = val.to_str()
        {
            builder = builder.header(name.as_str(), v);
        }
    }
    builder
        .body(Body::from_stream(resp.bytes_stream()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn unauthorized(msg: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, WWW_AUTH_BASIC)],
        msg.to_owned(),
    )
        .into_response()
}
