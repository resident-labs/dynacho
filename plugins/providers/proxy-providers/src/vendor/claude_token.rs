use std::io::Read;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Serialize;
use sha2::{Digest, Sha256};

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

pub(crate) fn generate_pkce_verifier() -> Result<String, VendorError> {
    let mut raw = [0_u8; 96];
    let mut file = std::fs::File::open("/dev/urandom")
        .map_err(|e| VendorError::Other(format!("open /dev/urandom: {e}")))?;
    file.read_exact(&mut raw)
        .map_err(|e| VendorError::Other(format!("read /dev/urandom: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(raw))
}

pub(crate) fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}
