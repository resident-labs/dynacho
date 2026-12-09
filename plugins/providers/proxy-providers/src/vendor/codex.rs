use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{StreamExt, stream};
use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_kernel::BoxFuture;
use serde_json::Value;

use crate::http_client::{BodyStream, parse_retry_after_headers};
use dyna_accounts_contracts::ModelOption;
use crate::stop_watch::StopWatch;
use crate::store::{AccountRecord, SecretString, Vendor};
use crate::{context_cell::ContextCell, now_unix_secs, stream_draft::StreamDraft};
use crate::vendor::codex_oauth::{
    encode_form_pairs, generate_pkce_verifier, normalize_redirect_uri, parse_exchange_response,
    parse_refresh_response,
};
use crate::vendor::codex_request::is_codex_compression_target;
use crate::vendor::{
    ErrorClassification, ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq,
    StartOAuthRes, VendorAdapter, VendorError, codex_stream, models,
};

pub const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub const CODEX_RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
pub const CODEX_AUTH_URL: &str = "https://auth.openai.com/oauth/authorize";
pub const CODEX_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const CODEX_DEFAULT_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
pub const CODEX_ORIGINATOR: &str = "codex-tui";
pub const CODEX_USER_AGENT: &str =
    "codex-tui/0.154.0 (Mac OS 26.5.2; arm64) iTerm.app/3.6.11 (codex-tui; 0.154.0)";
pub const CODEX_ROUTING_HINT_HEADER: &str = "X-Codex-Routing-Hint";
pub const CODEX_ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
pub const CODEX_DEFAULT_COMPRESSION_MIN_BYTES: usize = 1024;
pub const CODEX_DEFAULT_PLAN_TYPE: &str = "free";
pub const CODEX_STREAM_TRUNCATED_CODE: &str = "stream_truncated";

const CODEX_ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(2);
const CODEX_TRANSIENT_RETRY_BACKOFF: Duration = Duration::from_millis(500);
const CODEX_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodexHttpMethod {
    Get,
    Post,
}

#[derive(Clone)]
pub struct CodexHttpRequest {
    pub method: CodexHttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub allow_redirects: bool,
}

impl fmt::Debug for CodexHttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                if k.eq_ignore_ascii_case("authorization") {
                    (k.as_str(), "[REDACTED]")
                } else {
                    (k.as_str(), v.as_str())
                }
            })
            .collect();
        f.debug_struct("CodexHttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &redacted_headers)
            .field("body_len", &self.body.len())
            .field("allow_redirects", &self.allow_redirects)
            .finish()
    }
}

impl CodexHttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn set_header(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let name = name.into();
        let value = value.into();
        if let Some((_, existing)) = self
            .headers
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(&name))
        {
            *existing = value;
            return;
        }
        self.headers.push((name, value));
    }

    pub fn remove_header(&mut self, name: &str) {
        self.headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
    }
}

#[derive(Clone)]
pub struct CodexHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl fmt::Debug for CodexHttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexHttpResponse")
            .field("status", &self.status)
            .field("header_count", &self.headers.len())
            .field("body_len", &self.body.len())
            .finish()
    }
}

impl CodexHttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub struct CodexHttpStreamResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: BodyStream<VendorError>,
}

impl fmt::Debug for CodexHttpStreamResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexHttpStreamResponse")
            .field("status", &self.status)
            .field("header_count", &self.headers.len())
            .finish()
    }
}

impl CodexHttpStreamResponse {
    pub async fn collect(self) -> Result<CodexHttpResponse, VendorError> {
        let Self {
            status,
            headers,
            mut body,
        } = self;
        let mut out = Vec::new();
        while let Some(chunk) = body.next().await.transpose()? {
            out.extend_from_slice(&chunk);
        }
        Ok(CodexHttpResponse {
            status,
            headers,
            body: out,
        })
    }
}

pub trait CodexTransport: Send + Sync {
    fn execute<'a>(
        &'a self,
        req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<CodexHttpResponse, VendorError>>;

    fn execute_stream<'a>(
        &'a self,
        req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<CodexHttpStreamResponse, VendorError>> {
        Box::pin(async move {
            let CodexHttpResponse {
                status,
                headers,
                body,
            } = self.execute(req).await?;
            let body: BodyStream<VendorError> = Box::pin(stream::once(async move { Ok(body) }));
            Ok(CodexHttpStreamResponse {
                status,
                headers,
                body,
            })
        })
    }
}

pub trait ZstdEncoder: Send + Sync {
    fn compress(&self, input: &[u8]) -> Result<Vec<u8>, String>;
}

#[derive(Debug, Clone)]
pub struct CodexConfig {
    pub base_url: String,
    pub auth_url: String,
    pub token_url: String,
    pub client_id: String,
    pub originator: String,
    pub user_agent: String,
    pub compression_enabled: bool,
    pub compression_min_bytes: usize,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            base_url: CODEX_BASE_URL.to_owned(),
            auth_url: CODEX_AUTH_URL.to_owned(),
            token_url: CODEX_TOKEN_URL.to_owned(),
            client_id: CODEX_CLIENT_ID.to_owned(),
            originator: CODEX_ORIGINATOR.to_owned(),
            user_agent: CODEX_USER_AGENT.to_owned(),
            compression_enabled: true,
            compression_min_bytes: CODEX_DEFAULT_COMPRESSION_MIN_BYTES,
        }
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct CodexMetadataUpdate {
    pub chatgpt_account_id: Option<String>,
    pub email: Option<String>,
    pub plan_type: Option<String>,
    pub id_token: Option<String>,
}

impl fmt::Debug for CodexMetadataUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodexMetadataUpdate")
            .field("chatgpt_account_id", &self.chatgpt_account_id)
            .field("email", &self.email)
            .field("plan_type", &self.plan_type)
            .field("id_token", &self.id_token.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexJwtClaims {
    pub exp: Option<i64>,
    pub email: String,
    pub chatgpt_account_id: String,
    pub plan_type: String,
}

pub struct CodexAdapter {
    transport: Arc<dyn CodexTransport>,
    compressor: Option<Arc<dyn ZstdEncoder>>,
    config: CodexConfig,
    stream_ctx: ContextCell,
}

fn is_transient_server_error(err: &VendorError) -> bool {
    matches!(
        err,
        VendorError::HttpStatus {
            status: status @ 500..=599,
            code,
            ..
        } if code == &format!("http_{status}")
    )
}

pub(super) fn has_refusal_evidence(status: u16, body: &[u8], outer_code: Option<&Value>) -> bool {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let (err_type, err_code, message) = extract_error_fields(parsed.as_ref(), body, status);
    [err_type, err_code, message, lower_trimmed_str(outer_code)]
        .iter()
        .map(|field| field.to_ascii_lowercase())
        .any(|field| {
            [
                "rate_limit",
                "rate limit",
                "usage_limit",
                "usage limit",
                "quota",
                "capacity",
                "insufficient_balance",
            ]
            .iter()
            .any(|marker| field.contains(marker))
        })
}

struct PreparedCodexBody<'a> {
    url: &'a str,
    payload: &'a Value,
    raw_body: &'a [u8],
}

impl CodexAdapter {
    pub fn new(transport: Arc<dyn CodexTransport>) -> Self {
        Self::with_config(transport, CodexConfig::default())
    }

    pub fn with_config(transport: Arc<dyn CodexTransport>, config: CodexConfig) -> Self {
        Self {
            transport,
            compressor: None,
            config,
            stream_ctx: ContextCell::new(),
        }
    }

    pub fn with_compressor(mut self, compressor: Arc<dyn ZstdEncoder>) -> Self {
        self.compressor = Some(compressor);
        self
    }

    pub fn with_stream_context(mut self, stream_ctx: ContextCell) -> Self {
        self.stream_ctx = stream_ctx;
        self
    }

    pub fn config(&self) -> &CodexConfig {
        &self.config
    }

    async fn execute_complete(
        &self,
        account: &AccountRecord,
        req: CompleteReq,
        retry_available: &mut bool,
    ) -> Result<CompleteRes, VendorError> {
        let base_url = req
            .config
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.config.base_url);
        let url = format!("{}/responses", base_url.trim_end_matches('/'));
        let payload = build_codex_request_body(&req);
        let raw_body = serde_json::to_vec(&payload)
            .map_err(|err| VendorError::Other(format!("encode codex request failed: {err}")))?;
        let prepared = PreparedCodexBody {
            url: &url,
            payload: &payload,
            raw_body: &raw_body,
        };
        let http_req = self.build_complete_http_request(account, &req, &prepared);
        let session = req
            .stream_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let mut draft = StreamDraft::new(&self.stream_ctx, session);
        let mut stop = StopWatch::new(self.stream_ctx.get().zip(session));
        loop {
            let attempt = self
                .complete_attempt(
                    account,
                    (http_req.clone(), &raw_body),
                    &mut draft,
                    &mut stop,
                )
                .await;
            let failure = match attempt {
                Ok(res) => return Ok(res),
                Err(failure) => failure,
            };
            if !*retry_available
                || !failure.before_output
                || failure.refusal
                || !is_transient_server_error(&failure.err)
            {
                return Err(failure.err);
            }
            *retry_available = false;
            let backoff = tokio::time::sleep(CODEX_TRANSIENT_RETRY_BACKOFF);
            if stop.wait(backoff, &mut draft).await.is_none() || stop.requested().await {
                return Ok(codex_stream::stopped_response(&draft));
            }
        }
    }

    async fn complete_attempt(
        &self,
        account: &AccountRecord,
        request: (CodexHttpRequest, &[u8]),
        draft: &mut StreamDraft,
        stop: &mut StopWatch<'_>,
    ) -> Result<CompleteRes, codex_stream::StreamFailure> {
        let opening = self.send_with_zstd_fallback(request.0, request.1);
        let Some(resp) = stop.wait(opening, draft).await else {
            return Ok(codex_stream::stopped_response(draft));
        };
        let resp = resp.map_err(codex_stream::StreamFailure::not_retryable)?;
        if !(200..300).contains(&resp.status) {
            let Some(resp) = stop.wait(collect_completion_error(resp), draft).await else {
                return Ok(codex_stream::stopped_response(draft));
            };
            let resp = resp.map_err(codex_stream::StreamFailure::not_retryable)?;
            let refusal = has_refusal_evidence(resp.status, &resp.body, None);
            return Err(codex_stream::StreamFailure {
                err: classify_codex_http_error(
                    resp.status,
                    &resp.headers,
                    &resp.body,
                    account,
                    now_unix_secs(),
                ),
                before_output: true,
                refusal,
            });
        }
        codex_stream::read_response(resp, account, now_unix_secs(), draft, stop).await
    }

    fn build_complete_http_request(
        &self,
        account: &AccountRecord,
        req: &CompleteReq,
        prepared: &PreparedCodexBody<'_>,
    ) -> CodexHttpRequest {
        let (wire_body, compressed) = self.maybe_compress_body(prepared.url, prepared.raw_body);
        let mut headers = Vec::with_capacity(11);
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        if !account.grant.access_token.is_empty() {
            headers.push((
                "Authorization".to_owned(),
                format!("Bearer {}", account.grant.access_token.expose()),
            ));
        }
        headers.push(("Accept".to_owned(), "text/event-stream".to_owned()));
        headers.push((
            "Accept-Encoding".to_owned(),
            "gzip, deflate, br, zstd".to_owned(),
        ));
        headers.push(("Connection".to_owned(), "Keep-Alive".to_owned()));
        headers.push(("User-Agent".to_owned(), self.config.user_agent.clone()));
        headers.push(("Originator".to_owned(), self.config.originator.clone()));
        if let Some(account_id) = resolve_chatgpt_account_id(&account.vendor_meta_json) {
            headers.push(("Chatgpt-Account-Id".to_owned(), account_id));
        }
        if let Some(session_id) = req
            .stream_session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            headers.push(("Session-Id".to_owned(), session_id.to_owned()));
        }
        if let Some(hint) = build_routing_hint(&req.config.model, prepared.payload) {
            headers.push((CODEX_ROUTING_HINT_HEADER.to_owned(), hint));
        }
        if compressed {
            headers.push(("Content-Encoding".to_owned(), "zstd".to_owned()));
        }
        CodexHttpRequest {
            method: CodexHttpMethod::Post,
            url: prepared.url.to_owned(),
            headers,
            body: wire_body,
            allow_redirects: true,
        }
    }

    fn maybe_compress_body(&self, url: &str, raw_body: &[u8]) -> (Vec<u8>, bool) {
        if !self.config.compression_enabled
            || raw_body.len() < self.config.compression_min_bytes
            || !is_codex_compression_target(url)
        {
            return (raw_body.to_vec(), false);
        }
        let Some(compressor) = self.compressor.as_ref() else {
            return (raw_body.to_vec(), false);
        };
        match compressor.compress(raw_body) {
            Ok(compressed)
                if compressed.len() < raw_body.len()
                    && compressed.starts_with(&CODEX_ZSTD_MAGIC) =>
            {
                (compressed, true)
            }
            _ => (raw_body.to_vec(), false),
        }
    }

    async fn send_with_zstd_fallback(
        &self,
        req: CodexHttpRequest,
        raw_body: &[u8],
    ) -> Result<CodexHttpStreamResponse, VendorError> {
        let compressed = req
            .header("Content-Encoding")
            .is_some_and(|v| v.eq_ignore_ascii_case("zstd"));
        let mut fallback = req.clone();
        let resp = self.transport.execute_stream(req).await?;
        if !compressed || (resp.status != 400 && resp.status != 415) {
            return Ok(resp);
        }
        drop(resp);
        fallback.remove_header("Content-Encoding");
        fallback.body = raw_body.to_vec();
        self.transport.execute_stream(fallback).await
    }

    async fn execute_refresh(
        &self,
        account: &AccountRecord,
    ) -> Result<RefreshOutcome, VendorError> {
        if account.grant.refresh_token.is_empty() {
            return Err(VendorError::InvalidGrant {
                permanent: true,
                message: "missing refresh token".to_owned(),
            });
        }
        let form = encode_form_pairs(&[
            ("grant_type", "refresh_token"),
            ("client_id", &self.config.client_id),
            ("refresh_token", account.grant.refresh_token.expose()),
            ("scope", "openid profile email"),
        ]);
        let req = self.token_post_request(form.into_bytes());
        let resp = self.transport.execute_stream(req).await?;
        if is_temporary_refresh_status(resp.status) {
            return Err(classify_codex_refresh_error(resp.status, &[]));
        }
        let resp = resp.collect().await?;
        if resp.status != 200 {
            return Err(classify_codex_refresh_error(resp.status, &resp.body));
        }
        parse_refresh_response(&resp.body, account, now_unix_secs())
    }

    async fn execute_exchange_oauth(
        &self,
        req: ExchangeOAuthReq,
    ) -> Result<ExchangeOAuthRes, VendorError> {
        let redirect_uri = normalize_redirect_uri(&req.redirect_uri);
        let form = encode_form_pairs(&[
            ("grant_type", "authorization_code"),
            ("client_id", &self.config.client_id),
            ("code", req.code.expose()),
            ("redirect_uri", redirect_uri),
            ("code_verifier", req.pkce_verifier.expose()),
        ]);
        let http_req = self.token_post_request(form.into_bytes());
        let resp = tokio::time::timeout(CODEX_EXCHANGE_TIMEOUT, async {
            let resp = self.transport.execute_stream(http_req).await?;
            if matches!(resp.status, 408 | 500..=599) {
                return Err(classify_oauth_exchange_error(resp.status, &[]));
            }
            resp.collect().await
        })
        .await
        .map_err(|_| VendorError::ExchangeTimedOut)??;
        if resp.status != 200 {
            return Err(classify_oauth_exchange_error(resp.status, &resp.body));
        }
        parse_exchange_response(&resp.body, now_unix_secs())
    }

    fn token_post_request(&self, body: Vec<u8>) -> CodexHttpRequest {
        CodexHttpRequest {
            method: CodexHttpMethod::Post,
            url: self.config.token_url.clone(),
            headers: vec![
                (
                    "Content-Type".to_owned(),
                    "application/x-www-form-urlencoded".to_owned(),
                ),
                ("Accept".to_owned(), "application/json".to_owned()),
            ],
            body,
            allow_redirects: false,
        }
    }
}

impl VendorAdapter for CodexAdapter {
    fn vendor_id(&self) -> Vendor {
        Vendor::Codex
    }

    fn complete<'a>(
        &'a self,
        account: &'a AccountRecord,
        req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        Box::pin(async move { self.execute_complete(account, req, &mut true).await })
    }

    fn complete_with_retry_budget<'a>(
        &'a self,
        account: &'a AccountRecord,
        req: CompleteReq,
        retry_available: &'a mut bool,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        Box::pin(async move { self.execute_complete(account, req, retry_available).await })
    }

    fn refresh<'a>(
        &'a self,
        account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>> {
        Box::pin(async move { self.execute_refresh(account).await })
    }

    fn start_oauth<'a>(
        &'a self,
        req: StartOAuthReq,
    ) -> BoxFuture<'a, Result<StartOAuthRes, VendorError>> {
        Box::pin(async move {
            let verifier = generate_pkce_verifier()?;
            let challenge = compute_pkce_s256_challenge(&verifier);
            let auth_url = build_codex_auth_url(
                &self.config.auth_url,
                &self.config.client_id,
                normalize_redirect_uri(&req.redirect_uri),
                &req.state,
                &challenge,
            );
            Ok(StartOAuthRes {
                auth_url,
                pkce_verifier: SecretString::new(verifier),
                state: req.state,
            })
        })
    }

    fn exchange_oauth<'a>(
        &'a self,
        req: ExchangeOAuthReq,
    ) -> BoxFuture<'a, Result<ExchangeOAuthRes, VendorError>> {
        Box::pin(async move { self.execute_exchange_oauth(req).await })
    }

    fn list_models<'a>(
        &'a self,
        account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<Vec<ModelOption>, VendorError>> {
        Box::pin(models::fetch_codex_models(self.transport.as_ref(), &self.config, account))
    }

    fn static_models(&self) -> Vec<ModelOption> {
        models::codex_static_models()
    }

    fn classify_error(&self, err: &VendorError) -> ErrorClassification {
        classify_codex_vendor_error(err)
    }
}

async fn collect_completion_error(
    mut resp: CodexHttpStreamResponse,
) -> Result<CodexHttpResponse, VendorError> {
    let status = resp.status;
    let headers = std::mem::take(&mut resp.headers);
    let body = match tokio::time::timeout(CODEX_ERROR_BODY_TIMEOUT, resp.collect()).await {
        Ok(Ok(read)) => read.body,
        _ => Vec::new(),
    };
    Ok(CodexHttpResponse {
        status,
        headers,
        body,
    })
}

pub use super::codex_error::classify_codex_vendor_error;
pub use super::codex_oauth::{
    base64url_decode, base64url_encode, build_codex_auth_url, compute_pkce_s256_challenge,
    merge_codex_metadata, parse_jwt_claims, resolve_chatgpt_account_id,
};
pub use super::codex_request::{build_codex_request_body, build_routing_hint};

pub fn classify_codex_http_error(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    _account: &AccountRecord,
    now_secs: i64,
) -> VendorError {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let (raw_type, raw_code, raw_message) = extract_error_fields(parsed.as_ref(), body, status);
    let (status, code) = if status != 401 && is_usage_limit_error(&raw_type) {
        (429, "usage_limit_reached".to_owned())
    } else if status != 401
        && let Some(code) = detect_capacity_error_code(&raw_type, &raw_code, &raw_message)
    {
        (429, code.to_owned())
    } else {
        (
            status,
            normalize_error_code(status, &raw_type, &raw_code, &raw_message),
        )
    };
    let outer_code = parsed
        .as_ref()
        .filter(|_| raw_code.is_empty())
        .and_then(|root| root.get("code"));
    let (code, message) = completion_error_diagnostics(status, code, &raw_message, outer_code);
    let retry_after_secs = match super::codex_error::classify_codex_http_status(status, &code, None) {
        ErrorClassification::QuotaRefusal { .. } => parsed
            .as_ref()
            .and_then(|v| parse_usage_limit_reset_secs(v, now_secs))
            .or_else(|| parse_retry_after_headers(headers)),
        ErrorClassification::Cooldown { .. } => parse_retry_after_headers(headers),
        _ => None,
    };
    VendorError::HttpStatus {
        status,
        code,
        message,
        retry_after_secs,
    }
}

fn extract_error_fields(parsed: Option<&Value>, body: &[u8], status: u16) -> (String, String, String) {
    let Some(root) = parsed else {
        let text = String::from_utf8_lossy(body).trim().to_owned();
        let msg = if text.is_empty() {
            format!("HTTP {status}")
        } else {
            text
        };
        return (String::new(), String::new(), msg);
    };
    let err_string_code = root
        .get("error")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let err = error_object(root);
    let err_type = lower_trimmed_str(err.get("type").or_else(|| root.get("error_type")));
    let mut err_code = explicit_error_code(root, err);
    if err_code.is_empty()
        && let Some(s) = err_string_code
    {
        err_code = s;
    }
    let msg = non_empty_str(err.get("message"))
        .or_else(|| non_empty_str(root.get("message")))
        .or_else(|| non_empty_str(root.get("error_description")))
        .or_else(|| non_empty_str(err.get("code")))
        .or_else(|| (!err_code.is_empty()).then_some(err_code.as_str()))
        .map(str::to_owned)
        .unwrap_or_else(|| format!("HTTP {status}"));
    (err_type, err_code, msg)
}

fn error_object(root: &Value) -> &Value {
    root.get("error")
        .filter(|v| v.is_object())
        .or_else(|| {
            root.get("body")
                .and_then(|b| b.get("error"))
                .filter(|v| v.is_object())
        })
        .unwrap_or(root)
}

fn explicit_error_code(root: &Value, err: &Value) -> String {
    lower_trimmed_str(err.get("code").or_else(|| root.get("code")))
}

fn is_usage_limit_error(marker: &str) -> bool {
    marker.eq_ignore_ascii_case("usage_limit_reached")
}

fn detect_capacity_error_code(
    err_type: &str,
    err_code: &str,
    message: &str,
) -> Option<&'static str> {
    if !err_code.is_empty()
        && !matches!(
            err_code,
            "turn_rate_limit_exceeded" | "model_at_capacity" | "model_is_at_capacity"
        )
    {
        return None;
    }
    if err_code == "turn_rate_limit_exceeded" {
        return Some("turn_rate_limit_exceeded");
    }
    if err_code == "model_at_capacity" || err_code == "model_is_at_capacity" {
        return Some("model_at_capacity");
    }
    let lower_msg = message.to_ascii_lowercase();
    if lower_msg.contains("model is at capacity")
        || lower_msg.contains("model_at_capacity")
        || (lower_msg.contains("model") && lower_msg.contains("at capacity"))
    {
        return Some("model_at_capacity");
    }
    if err_type == "rate_limit_error" && lower_msg.contains("at capacity") {
        return Some("turn_rate_limit_exceeded");
    }
    None
}

fn normalize_error_code(status: u16, err_type: &str, err_code: &str, message: &str) -> String {
    let lower_msg = message.to_ascii_lowercase();
    if status == 401
        || err_type == "authentication_error"
        || err_code == "invalid_api_key"
        || lower_msg.contains("invalid or expired token")
        || lower_msg.contains("refresh_token_reused")
    {
        return "auth_unavailable".to_owned();
    }
    if status == 413
        || is_context_error_code(err_code)
        || lower_msg.contains("context length")
    {
        return "context_too_large".to_owned();
    }
    if !err_code.is_empty() {
        return err_code.to_owned();
    }
    if !err_type.is_empty() {
        return err_type.to_owned();
    }
    format!("http_{status}")
}

pub(super) fn has_string_quota_marker(root: &Value) -> bool {
    is_usage_limit_error(&lower_trimmed_str(root.get("error")))
        && explicit_error_code(root, error_object(root)).is_empty()
}

fn parse_usage_limit_reset_secs(root: &Value, now_secs: i64) -> Option<u64> {
    let candidates = [
        root.get("error"),
        Some(root),
        root.get("body").and_then(|b| b.get("error")),
    ];
    let string_quota = has_string_quota_marker(root);
    for candidate in candidates.into_iter().flatten() {
        if !is_usage_limit_error(&lower_trimmed_str(candidate.get("type")))
            && !is_usage_limit_error(&lower_trimmed_str(candidate.get("code")))
            && !(string_quota && std::ptr::eq(candidate, root))
        {
            continue;
        }
        if let Some(resets_at) = candidate.get("resets_at").and_then(Value::as_i64)
            && resets_at > now_secs
        {
            return u64::try_from(resets_at - now_secs).ok();
        }
        if let Some(resets_in) = candidate.get("resets_in_seconds").and_then(Value::as_u64)
            && resets_in > 0
        {
            return Some(resets_in);
        }
    }
    None
}

fn is_temporary_refresh_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500..=599)
}

fn classify_codex_refresh_error(status: u16, body: &[u8]) -> VendorError {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let (_, code, _) = extract_error_fields(parsed.as_ref(), body, status);
    let message = format!("Codex token endpoint returned HTTP {status}");
    let transient = is_temporary_refresh_status(status);
    let is_permanent = !transient
        && (status == 401
            || matches!(
                code.as_str(),
                "refresh_token_reused"
                    | "refresh_token_expired"
                    | "refresh_token_invalidated"
                    | "token_revoked"
                    | "invalid_grant"
                    | "invalid_client"
            ));
    if is_permanent {
        return VendorError::InvalidGrant {
            permanent: true,
            message,
        };
    }
    VendorError::HttpStatus {
        status,
        code: format!("refresh_http_{status}"),
        message,
        retry_after_secs: None,
    }
}

fn classify_oauth_exchange_error(status: u16, body: &[u8]) -> VendorError {
    if status == 408 {
        return VendorError::ExchangeTimedOut;
    }
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let (_, code, _) = extract_error_fields(parsed.as_ref(), body, status);
    let message = format!("Codex token endpoint returned HTTP {status}");
    if !(500..=599).contains(&status)
        && (status == 401 || matches!(code.as_str(), "invalid_grant" | "invalid_client"))
    {
        return VendorError::InvalidGrant {
            permanent: true,
            message,
        };
    }
    VendorError::HttpStatus {
        status,
        code: format!("oauth_http_{status}"),
        message,
        retry_after_secs: None,
    }
}

fn is_context_error_code(code: &str) -> bool {
    matches!(code, "context_length_exceeded" | "context_too_large")
}

fn completion_error_diagnostics(
    status: u16,
    code: String,
    raw_message: &str,
    outer_code: Option<&Value>,
) -> (String, String) {
    let code = if code == "invalid_api_key" {
        "auth_unavailable".to_owned()
    } else {
        code
    };
    let message = match code.as_str() {
        "auth_unavailable" | "authentication_error" => "Codex authentication failed",
        "context_too_large" => "Codex request exceeded the context limit",
        "usage_limit_reached" | "insufficient_balance" => "Codex usage limit reached",
        "turn_rate_limit_exceeded" | "model_at_capacity" | "model_is_at_capacity" => {
            "Codex model is at capacity"
        }
        "cyber_policy" => "Codex declined the request under its safety policy",
        CODEX_STREAM_TRUNCATED_CODE if status == 502 => "Codex stream ended before completion",
        _ if suggests_context_overflow(&code)
            || suggests_context_overflow(raw_message)
            || (status == 400 && is_context_error_code(&lower_trimmed_str(outer_code))) =>
        {
            return (
                "context_too_large".to_owned(),
                "Codex request exceeded the context limit".to_owned(),
            );
        }
        _ => {
            return (
                format!("http_{status}"),
                format!("Codex upstream error (HTTP {status})"),
            );
        }
    };
    (code, message.to_owned())
}

fn suggests_context_overflow(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "context",
        "too long",
        "maximum number of tokens",
        "token limit",
        "too many tokens",
    ]
    .iter()
    .any(|phrase| message.contains(phrase))
}

pub(crate) fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) fn lower_trimmed_str(val: Option<&Value>) -> String {
    val.and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "codex_tests.rs"]
mod tests;
