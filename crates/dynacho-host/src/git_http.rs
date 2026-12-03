use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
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

async fn handle_info_refs(
    State(state): State<GitHttpState>,
    Path((owner, repo_git)): Path<(String, String)>,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let service = query_param(uri.query(), "service").unwrap_or_default();
    if !matches!(service, "git-upload-pack" | "git-receive-pack") {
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
        Err(err) => return err.into_response(),
    };
    let Some((upstream, gh_token)) = allow_credentials(&state, auth) else {
        return (StatusCode::SERVICE_UNAVAILABLE, "repository access unavailable").into_response();
    };
    let url = format!("{upstream}/{repo}.git/info/refs?service={service}");
    proxy_request(
        &state.client,
        ProxyReq {
            method: wreq::Method::GET,
            url: &url,
            headers: &headers,
            gh_token: &gh_token,
            content_encoding: None,
            body: None,
        },
    )
    .await
}

fn query_param<'a>(query: Option<&'a str>, key: &str) -> Option<&'a str> {
    query?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then_some(v)
    })
}

struct ProxyReq<'a> {
    method: wreq::Method,
    url: &'a str,
    headers: &'a HeaderMap,
    gh_token: &'a str,
    content_encoding: Option<&'a str>,
    body: Option<Vec<u8>>,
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
        Err(err) => return err.into_response(),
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
        ProxyReq {
            method: wreq::Method::POST,
            url: &url,
            headers: &headers,
            gh_token: &gh_token,
            content_encoding: headers.get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()),
            body: Some(bytes.to_vec()),
        },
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
    if let Some(resp) = reject_non_identity_encoding(&headers) {
        return resp;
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
        Err(err) => return err.into_response(),
    };
    if auth.status == "deny_push" {
        return refuse_push(&parsed.refs, auth.reason.as_deref(), parsed.sideband);
    }
    let Some((upstream, gh_token)) = allow_credentials(&state, auth) else {
        return (StatusCode::SERVICE_UNAVAILABLE, "repository access unavailable").into_response();
    };
    let url = format!("{upstream}/{repo}.git/git-receive-pack");
    proxy_request(
        &state.client,
        ProxyReq {
            method: wreq::Method::POST,
            url: &url,
            headers: &headers,
            gh_token: &gh_token,
            content_encoding: None,
            body: Some(bytes.to_vec()),
        },
    )
    .await
}

fn reject_non_identity_encoding(headers: &HeaderMap) -> Option<Response> {
    if let Some(enc) = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        && !enc.is_empty()
        && !enc.eq_ignore_ascii_case("identity")
    {
        return Some(
            (StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported content encoding").into_response(),
        );
    }
    None
}

fn refuse_push(refs: &[String], reason: Option<&str>, sideband: bool) -> Response {
    let reason = reason.unwrap_or("push refused by branch policy");
    let report = frame_receive_pack_refusal(refs, reason, sideband);
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            "application/x-git-receive-pack-result",
        )],
        report,
    )
        .into_response()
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

enum AuthError {
    Unauthorized(String),
    Forbidden(String),
    Unavailable(&'static str),
    Internal(&'static str),
}

impl AuthError {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthorized(msg) => unauthorized(&msg),
            Self::Forbidden(msg) => (StatusCode::FORBIDDEN, msg).into_response(),
            Self::Unavailable(msg) => (StatusCode::SERVICE_UNAVAILABLE, msg).into_response(),
            Self::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response(),
        }
    }
}

async fn authorize(
    state: &GitHttpState,
    token: &str,
    repo: &str,
    op: &str,
    refs: &[String],
) -> Result<AuthorizeRes, AuthError> {
    let payload = Payload::json(&json!({
        "token": token,
        "repo": repo,
        "op": op,
        "refs": refs,
    }))
    .map_err(|_| AuthError::Internal("failed to encode authorization request"))?;
    let raw = state
        .owner
        .call_service(GITHUB_SERVICE, "authorize_git_http", payload)
        .await
        .map_err(|_| AuthError::Unavailable("repository access unavailable"))?;
    let res: AuthorizeRes = raw
        .parse_json()
        .map_err(|_| AuthError::Internal("invalid authorization response"))?;
    match res.status.as_str() {
        "allow" | "deny_push" => Ok(res),
        "unauthorized" => Err(AuthError::Unauthorized(
            res.reason.unwrap_or_else(|| "unauthorized".to_owned()),
        )),
        "forbidden" => Err(AuthError::Forbidden(
            res.reason.unwrap_or_else(|| "forbidden".to_owned()),
        )),
        _ => Err(AuthError::Unavailable("repository access unavailable")),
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

async fn proxy_request(client: &wreq::Client, req_in: ProxyReq<'_>) -> Response {
    let basic = base64::engine::general_purpose::STANDARD
        .encode(format!("x-access-token:{}", req_in.gh_token));
    let mut req = client
        .request(req_in.method, req_in.url)
        .header("authorization", format!("Basic {basic}"));
    for name in ["content-type", "git-protocol", "accept"] {
        if let Some(val) = req_in.headers.get(name).and_then(|v| v.to_str().ok()) {
            req = req.header(name, val);
        }
    }
    if let Some(encoding) = req_in.content_encoding {
        req = req.header("content-encoding", encoding);
    }
    if let Some(bytes) = req_in.body {
        req = req.body(bytes);
    }
    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(err) => {
            let msg = err
                .to_string()
                .replace(req_in.gh_token, "[redacted]")
                .replace(&basic, "[redacted]");
            return (StatusCode::BAD_GATEWAY, format!("upstream git failed: {msg}")).into_response();
        }
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    for (name, val) in resp.headers() {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "content-type" | "cache-control" | "pragma" | "expires"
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

#[cfg(test)]
mod tests;
