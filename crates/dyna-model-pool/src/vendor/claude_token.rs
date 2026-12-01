use serde::Serialize;

use crate::http_client::{
    HttpMethod, HttpRequest, OrderedHeaders, RedirectMode, USAGE_MAX_BODY_BYTES,
};
use crate::store::SecretString;
use crate::vendor::claude::CLAUDE_OAUTH_CLIENT_ID;
use crate::vendor::{ExchangeOAuthReq, VendorError};

#[derive(Serialize)]
struct AuthorizationCodeExchange<'a> {
    grant_type: &'a str,
    code: &'a str,
    redirect_uri: &'a str,
    client_id: &'a str,
    code_verifier: &'a str,
    state: &'a str,
}

pub(crate) fn exchange_body(req: &ExchangeOAuthReq) -> Result<Vec<u8>, VendorError> {
    serde_json::to_vec(&AuthorizationCodeExchange {
        grant_type: "authorization_code",
        code: req.code.expose(),
        redirect_uri: &req.redirect_uri,
        client_id: CLAUDE_OAUTH_CLIENT_ID,
        code_verifier: req.pkce_verifier.expose(),
        state: &req.state,
    })
    .map_err(|e| VendorError::Other(e.to_string()))
}

pub(crate) fn axios_headers() -> OrderedHeaders {
    let mut headers = OrderedHeaders::new();
    headers.push("Accept", "application/json, text/plain, */*");
    headers.push("Content-Type", "application/json");
    headers.push("User-Agent", "axios/1.15.2");
    headers.push("Accept-Encoding", "gzip, compress, deflate, br");
    headers.push("Connection", "close");
    headers
}

pub(crate) fn control_plane_get(
    url: String,
    access_token: &SecretString,
    beta: Option<&str>,
) -> HttpRequest {
    let mut headers = axios_headers();
    headers.push("Authorization", format!("Bearer {}", access_token.expose()));
    headers.push("Cache-Control", "no-cache");
    if let Some(beta) = beta {
        headers.push("anthropic-beta", beta);
    }
    HttpRequest {
        method: HttpMethod::Get,
        url,
        headers,
        body: Vec::new(),
        redirect: RedirectMode::None,
        max_body_bytes: USAGE_MAX_BODY_BYTES,
    }
}
