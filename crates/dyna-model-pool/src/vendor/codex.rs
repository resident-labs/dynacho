use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use nacho_contracts::llm::{
    ChatMessage, CompleteReq, CompleteRes, ImageAttachment, ReasoningEffort, TokenUsage, ToolCall,
    ToolDef,
};
use nacho_kernel::BoxFuture;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::quota::{BalanceState, QuotaReading, QuotaWindow, now_unix_secs};
use crate::store::{AccountRecord, SecretString, TokenGrant, Vendor};
use crate::vendor::{
    ErrorClassification, ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq,
    StartOAuthRes, VendorAdapter, VendorError,
};

pub const CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub const CODEX_RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
pub const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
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

const MAX_ERROR_MESSAGE_LEN: usize = 256;
const DEFAULT_CAPACITY_COOLDOWN_SECS: u64 = 15;
const MAX_RESET_HORIZON_SECS: i64 = 366 * 86_400;
const UNIX_MILLIS_THRESHOLD: i64 = 100_000_000_000;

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

pub trait CodexTransport: Send + Sync {
    fn execute<'a>(
        &'a self,
        req: CodexHttpRequest,
    ) -> BoxFuture<'a, Result<CodexHttpResponse, VendorError>>;
}

pub trait ZstdEncoder: Send + Sync {
    fn compress(&self, input: &[u8]) -> Result<Vec<u8>, String>;
}

#[derive(Debug, Clone)]
pub struct CodexConfig {
    pub base_url: String,
    pub usage_url: String,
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
            usage_url: CODEX_USAGE_URL.to_owned(),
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
    pub email: String,
    pub chatgpt_account_id: String,
    pub plan_type: String,
}

pub struct CodexAdapter {
    transport: Arc<dyn CodexTransport>,
    compressor: Option<Arc<dyn ZstdEncoder>>,
    config: CodexConfig,
}

struct PreparedCodexBody<'a> {
    url: &'a str,
    payload: &'a Value,
    raw_body: &'a [u8],
}

impl CodexAdapter {
    pub fn new(transport: Arc<dyn CodexTransport>) -> Self {
        Self {
            transport,
            compressor: None,
            config: CodexConfig::default(),
        }
    }

    pub fn with_config(transport: Arc<dyn CodexTransport>, config: CodexConfig) -> Self {
        Self {
            transport,
            compressor: None,
            config,
        }
    }

    pub fn with_compressor(mut self, compressor: Arc<dyn ZstdEncoder>) -> Self {
        self.compressor = Some(compressor);
        self
    }

    pub fn config(&self) -> &CodexConfig {
        &self.config
    }

    async fn execute_complete(
        &self,
        account: &AccountRecord,
        req: CompleteReq,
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
        let resp = self.send_with_zstd_fallback(http_req, &raw_body).await?;
        if !(200..300).contains(&resp.status) {
            return Err(classify_codex_http_error(
                resp.status,
                &resp.headers,
                &resp.body,
                account,
                now_unix_secs(),
            ));
        }
        parse_codex_sse_response(&resp.body, account, now_unix_secs())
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
    ) -> Result<CodexHttpResponse, VendorError> {
        let compressed = req
            .header("Content-Encoding")
            .is_some_and(|v| v.eq_ignore_ascii_case("zstd"));
        let mut fallback = req.clone();
        let resp = self.transport.execute(req).await?;
        if !compressed || (resp.status != 400 && resp.status != 415) {
            return Ok(resp);
        }
        fallback.remove_header("Content-Encoding");
        fallback.body = raw_body.to_vec();
        self.transport.execute(fallback).await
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
        let req = CodexHttpRequest {
            method: CodexHttpMethod::Post,
            url: self.config.token_url.clone(),
            headers: vec![
                (
                    "Content-Type".to_owned(),
                    "application/x-www-form-urlencoded".to_owned(),
                ),
                ("Accept".to_owned(), "application/json".to_owned()),
            ],
            body: form.into_bytes(),
            allow_redirects: false,
        };
        let resp = self.transport.execute(req).await?;
        if resp.status != 200 {
            return Err(classify_codex_refresh_error(
                resp.status,
                &resp.body,
                account,
            ));
        }
        parse_refresh_response(&resp.body, account, now_unix_secs())
    }

    async fn execute_fetch_usage(
        &self,
        account: &AccountRecord,
    ) -> Result<QuotaReading, VendorError> {
        if account.grant.access_token.is_empty() {
            return Err(VendorError::Other(
                "missing access token for codex usage read".to_owned(),
            ));
        }
        let Some(account_id) = resolve_chatgpt_account_id(&account.vendor_meta_json) else {
            return Err(VendorError::Other(
                "missing chatgpt_account_id for codex usage read".to_owned(),
            ));
        };
        let req = CodexHttpRequest {
            method: CodexHttpMethod::Get,
            url: self.config.usage_url.clone(),
            headers: vec![
                (
                    "Authorization".to_owned(),
                    format!("Bearer {}", account.grant.access_token.expose()),
                ),
                ("Accept".to_owned(), "application/json".to_owned()),
                ("Chatgpt-Account-Id".to_owned(), account_id),
                ("User-Agent".to_owned(), self.config.user_agent.clone()),
            ],
            body: Vec::new(),
            allow_redirects: false,
        };
        let resp = self.transport.execute(req).await?;
        parse_codex_usage_response(resp.status, &resp.headers, &resp.body, now_unix_secs())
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
        let http_req = CodexHttpRequest {
            method: CodexHttpMethod::Post,
            url: self.config.token_url.clone(),
            headers: vec![
                (
                    "Content-Type".to_owned(),
                    "application/x-www-form-urlencoded".to_owned(),
                ),
                ("Accept".to_owned(), "application/json".to_owned()),
            ],
            body: form.into_bytes(),
            allow_redirects: false,
        };
        let resp = self.transport.execute(http_req).await?;
        let secrets = [req.code.expose(), req.pkce_verifier.expose()];
        if resp.status != 200 {
            return Err(classify_oauth_exchange_error(
                resp.status,
                &resp.body,
                &secrets,
            ));
        }
        parse_exchange_response(&resp.body, now_unix_secs())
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
        Box::pin(async move { self.execute_complete(account, req).await })
    }

    fn refresh<'a>(
        &'a self,
        account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>> {
        Box::pin(async move { self.execute_refresh(account).await })
    }

    fn fetch_usage<'a>(
        &'a self,
        account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<QuotaReading, VendorError>> {
        Box::pin(async move { self.execute_fetch_usage(account).await })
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

    fn classify_error(&self, err: &VendorError) -> ErrorClassification {
        classify_codex_vendor_error(err)
    }
}

pub fn classify_codex_vendor_error(err: &VendorError) -> ErrorClassification {
    match err {
        VendorError::InvalidGrant { permanent, message } => ErrorClassification::Quarantine {
            permanent: *permanent,
            reason: message.clone(),
        },
        VendorError::HttpStatus {
            status,
            code,
            retry_after_secs,
            ..
        } => classify_codex_http_status(*status, code, *retry_after_secs),
        VendorError::Network(_) => ErrorClassification::Transient,
        VendorError::NotImplemented(_) | VendorError::Other(_) => ErrorClassification::Fatal,
    }
}

fn classify_codex_http_status(
    status: u16,
    code: &str,
    retry_after_secs: Option<u64>,
) -> ErrorClassification {
    let lower = code.trim().to_ascii_lowercase();
    if status == 401
        || matches!(
            lower.as_str(),
            "auth_unavailable" | "authentication_error" | "invalid_api_key"
        )
    {
        return ErrorClassification::Unauthorized;
    }
    if matches!(
        lower.as_str(),
        "turn_rate_limit_exceeded" | "model_at_capacity" | "model_is_at_capacity"
    ) {
        return ErrorClassification::Cooldown {
            duration: Duration::from_secs(retry_after_secs.unwrap_or(DEFAULT_CAPACITY_COOLDOWN_SECS)),
            model_scoped: true,
        };
    }
    if status == 429 || status == 402 || lower == "usage_limit_reached" || lower == "insufficient_balance" {
        return ErrorClassification::QuotaRefusal {
            retry_after: retry_after_secs.map(Duration::from_secs),
            model_scoped: false,
        };
    }
    if status == 502 && lower == CODEX_STREAM_TRUNCATED_CODE {
        return ErrorClassification::Fatal;
    }
    if (500..=599).contains(&status) {
        return ErrorClassification::Transient;
    }
    ErrorClassification::Fatal
}

pub fn build_codex_request_body(req: &CompleteReq) -> Value {
    let mut instructions = Vec::new();
    let mut input = Vec::new();
    for msg in &req.messages {
        append_chat_message(msg, &mut instructions, &mut input);
    }
    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(req.config.model.trim().to_owned()));
    body.insert("instructions".to_owned(), Value::String(instructions.join("\n\n")));
    body.insert("input".to_owned(), Value::Array(input));
    body.insert("stream".to_owned(), Value::Bool(true));
    body.insert("store".to_owned(), Value::Bool(false));
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req.tools.iter().map(translate_tool_def).collect();
        body.insert("tools".to_owned(), Value::Array(tools));
        body.insert("parallel_tool_calls".to_owned(), Value::Bool(true));
    }
    if let Some(effort) = req.config.reasoning_effort.and_then(reasoning_effort_str) {
        body.insert(
            "reasoning".to_owned(),
            json!({ "effort": effort, "summary": "auto" }),
        );
    }
    if let Some(session_id) = req
        .stream_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        body.insert(
            "prompt_cache_key".to_owned(),
            Value::String(session_id.to_owned()),
        );
    }
    Value::Object(body)
}

fn append_chat_message(
    msg: &ChatMessage,
    instructions: &mut Vec<String>,
    input: &mut Vec<Value>,
) {
    match msg.role.trim().to_ascii_lowercase().as_str() {
        "system" | "developer" => {
            let trimmed = msg.content.trim();
            if !trimmed.is_empty() {
                instructions.push(trimmed.to_owned());
            }
        }
        "assistant" => append_assistant_message(msg, input),
        "tool" => {
            let call_id = msg.tool_call_id.clone().unwrap_or_default();
            input.push(json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": msg.content,
            }));
        }
        _ => append_user_message(msg, input),
    }
}

fn append_user_message(msg: &ChatMessage, input: &mut Vec<Value>) {
    let mut parts = Vec::new();
    if !msg.content.is_empty() || msg.images.is_empty() {
        parts.push(json!({ "type": "input_text", "text": msg.content }));
    }
    for img in &msg.images {
        parts.push(translate_image_attachment(img));
    }
    input.push(json!({
        "type": "message",
        "role": "user",
        "content": parts,
    }));
}

fn append_assistant_message(msg: &ChatMessage, input: &mut Vec<Value>) {
    if !msg.content.is_empty() {
        input.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": msg.content }],
        }));
    }
    for tc in &msg.tool_calls {
        input.push(json!({
            "type": "function_call",
            "call_id": tc.id,
            "name": tc.name,
            "arguments": tc.arguments,
        }));
    }
}

fn translate_image_attachment(img: &ImageAttachment) -> Value {
    let mime = if img.mime_type.trim().is_empty() {
        "image/png"
    } else {
        img.mime_type.trim()
    };
    let data_url = format!("data:{mime};base64,{}", img.data_base64);
    json!({
        "type": "input_image",
        "image_url": data_url,
    })
}

fn translate_tool_def(tool: &ToolDef) -> Value {
    json!({
        "type": "function",
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.parameters,
    })
}

fn reasoning_effort_str(effort: ReasoningEffort) -> Option<&'static str> {
    match effort {
        ReasoningEffort::Off => None,
        ReasoningEffort::Low => Some("low"),
        ReasoningEffort::Medium => Some("medium"),
        ReasoningEffort::High => Some("high"),
        ReasoningEffort::Extra => Some("xhigh"),
    }
}

pub fn build_routing_hint(model: &str, payload: &Value) -> Option<String> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    let tier = payload
        .get("service_tier")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match tier {
        Some(t) => Some(format!("model={model};tier={t}")),
        None => Some(format!("model={model}")),
    }
}

fn is_codex_compression_target(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return false;
    };
    let host = authority.split(':').next().unwrap_or("");
    host.eq_ignore_ascii_case("chatgpt.com") && path.starts_with("backend-api/codex/")
}

#[derive(Default)]
struct SseAccumulator {
    text_parts: Vec<String>,
    streamed_text_items: HashSet<String>,
    tool_calls_by_index: BTreeMap<usize, ToolCall>,
    tool_index_by_item_id: BTreeMap<String, usize>,
    output_items_by_index: BTreeMap<usize, Value>,
    output_items_fallback: Vec<Value>,
    saw_output_delta: bool,
    saw_terminal: bool,
}

pub fn parse_codex_sse_response(
    body: &[u8],
    account: &AccountRecord,
    now_secs: i64,
) -> Result<CompleteRes, VendorError> {
    let text = std::str::from_utf8(body).map_err(|_| truncated_stream_error("invalid UTF-8 SSE stream"))?;
    let mut acc = SseAccumulator::default();
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        let Some(rest) = line.strip_prefix("data:") else {
            continue;
        };
        let data = rest.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let event: Value = serde_json::from_str(data)
            .map_err(|_| truncated_stream_error("malformed SSE frame from upstream"))?;
        if let Some(res) = process_sse_event(&event, &mut acc, account, now_secs)? {
            return Ok(res);
        }
    }
    if !acc.saw_terminal {
        return Err(truncated_stream_error(
            "upstream stream closed before response.completed",
        ));
    }
    Err(truncated_stream_error(
        "upstream stream ended without terminal response payload",
    ))
}

fn process_sse_event(
    event: &Value,
    acc: &mut SseAccumulator,
    account: &AccountRecord,
    now_secs: i64,
) -> Result<Option<CompleteRes>, VendorError> {
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("");
    match event_type {
        "error" | "response.failed" => {
            Err(classify_sse_terminal_error(event, account, now_secs))
        }
        "response.output_text.delta" => {
            handle_output_text_delta(event, acc);
            Ok(None)
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            if non_empty_str(event.get("delta")).is_some() {
                acc.saw_output_delta = true;
            }
            Ok(None)
        }
        "response.output_item.added" => {
            handle_output_item_added(event, acc);
            Ok(None)
        }
        "response.function_call_arguments.delta" => {
            handle_function_call_args_delta(event, acc);
            Ok(None)
        }
        "response.function_call_arguments.done" => {
            handle_function_call_args_done(event, acc);
            Ok(None)
        }
        "response.output_item.done" => {
            handle_output_item_done(event, acc);
            Ok(None)
        }
        "response.completed" | "response.done" | "response.incomplete" => {
            acc.saw_terminal = true;
            finalize_terminal_event(event, event_type, acc).map(Some)
        }
        _ => Ok(None),
    }
}

fn handle_output_text_delta(event: &Value, acc: &mut SseAccumulator) {
    let Some(delta) = event.get("delta").and_then(Value::as_str) else {
        return;
    };
    if delta.is_empty() {
        return;
    }
    acc.saw_output_delta = true;
    acc.text_parts.push(delta.to_owned());
    if let Some(key) = item_key_from_event(event) {
        acc.streamed_text_items.insert(key);
    }
}

fn handle_output_item_added(event: &Value, acc: &mut SseAccumulator) {
    let Some(item) = event.get("item") else {
        return;
    };
    if item.get("type").and_then(Value::as_str) != Some("function_call") {
        return;
    }
    let idx = event_output_index(event, acc.tool_calls_by_index.len());
    let call_id = non_empty_str(item.get("call_id"))
        .or_else(|| non_empty_str(item.get("id")))
        .unwrap_or("")
        .to_owned();
    let name = non_empty_str(item.get("name")).unwrap_or("").to_owned();
    let arguments = item
        .get("arguments")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if let Some(item_id) = non_empty_str(item.get("id")) {
        acc.tool_index_by_item_id.insert(item_id.to_owned(), idx);
    }
    acc.tool_calls_by_index.insert(
        idx,
        ToolCall {
            id: call_id,
            name,
            arguments,
        },
    );
}

fn handle_function_call_args_delta(event: &Value, acc: &mut SseAccumulator) {
    let Some(delta) = event.get("delta").and_then(Value::as_str) else {
        return;
    };
    if delta.is_empty() {
        return;
    }
    acc.saw_output_delta = true;
    let idx = resolve_tool_index(event, acc);
    let entry = acc.tool_calls_by_index.entry(idx).or_insert_with(|| ToolCall {
        id: non_empty_str(event.get("call_id"))
            .or_else(|| non_empty_str(event.get("item_id")))
            .unwrap_or("")
            .to_owned(),
        name: non_empty_str(event.get("name")).unwrap_or("").to_owned(),
        arguments: String::new(),
    });
    entry.arguments.push_str(delta);
}

fn handle_function_call_args_done(event: &Value, acc: &mut SseAccumulator) {
    let Some(args) = event.get("arguments").and_then(Value::as_str) else {
        return;
    };
    let idx = resolve_tool_index(event, acc);
    if let Some(entry) = acc.tool_calls_by_index.get_mut(&idx) {
        entry.arguments = args.to_owned();
    }
}

fn handle_output_item_done(event: &Value, acc: &mut SseAccumulator) {
    let Some(item) = event.get("item") else {
        return;
    };
    if !item.is_object() {
        return;
    }
    if let Some(idx) = event.get("output_index").and_then(Value::as_u64) {
        let idx = usize::try_from(idx).unwrap_or(usize::MAX);
        acc.output_items_by_index.insert(idx, item.clone());
    } else {
        acc.output_items_fallback.push(item.clone());
    }
}

fn finalize_terminal_event(
    event: &Value,
    event_type: &str,
    acc: &SseAccumulator,
) -> Result<CompleteRes, VendorError> {
    let response = event.get("response").unwrap_or(event);
    let items = collect_completed_output_items(response, acc);
    if event_type == "response.incomplete"
        && items.is_empty()
        && !acc.saw_output_delta
        && acc.text_parts.is_empty()
        && acc.tool_calls_by_index.is_empty()
    {
        return Err(truncated_stream_error(
            "upstream returned empty incomplete response",
        ));
    }
    let content = assemble_final_content(&items, acc);
    let tool_calls = assemble_final_tool_calls(&items, acc);
    let usage = parse_response_usage(response);
    let finish_reason = resolve_finish_reason(event_type, response, !tool_calls.is_empty());
    Ok(CompleteRes {
        content,
        tool_calls,
        finish_reason,
        usage,
    })
}

fn collect_completed_output_items(response: &Value, acc: &SseAccumulator) -> Vec<Value> {
    if let Some(arr) = response.get("output").and_then(Value::as_array)
        && !arr.is_empty()
    {
        return arr.clone();
    }
    let mut items: Vec<Value> = acc.output_items_by_index.values().cloned().collect();
    items.extend(acc.output_items_fallback.iter().cloned());
    items
}

fn assemble_final_content(items: &[Value], acc: &SseAccumulator) -> String {
    let mut out = acc.text_parts.concat();
    for (idx, item) in items.iter().enumerate() {
        if item.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let item_id = non_empty_str(item.get("id"));
        let already_streamed = item_id.is_some_and(|id| acc.streamed_text_items.contains(id))
            || acc.streamed_text_items.contains(&format!("idx:{idx}"));
        if already_streamed {
            continue;
        }
        if let Some(parts) = item.get("content").and_then(Value::as_array) {
            for part in parts {
                if matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("output_text" | "text")
                ) && let Some(t) = part.get("text").and_then(Value::as_str)
                {
                    out.push_str(t);
                }
            }
        }
    }
    out
}

fn assemble_final_tool_calls(items: &[Value], acc: &SseAccumulator) -> Vec<ToolCall> {
    let mut from_items = Vec::new();
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            continue;
        }
        let id = non_empty_str(item.get("call_id"))
            .or_else(|| non_empty_str(item.get("id")))
            .unwrap_or("")
            .to_owned();
        let name = non_empty_str(item.get("name")).unwrap_or("").to_owned();
        let arguments = item
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        from_items.push(ToolCall {
            id,
            name,
            arguments,
        });
    }
    if !from_items.is_empty() {
        return from_items;
    }
    acc.tool_calls_by_index.values().cloned().collect()
}

fn parse_response_usage(response: &Value) -> Option<TokenUsage> {
    let usage = response.get("usage")?;
    let input = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_u64);
    let output = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_u64);
    if input.is_none() && output.is_none() {
        return None;
    }
    Some(TokenUsage {
        prompt_tokens: u32::try_from(input.unwrap_or(0)).unwrap_or(u32::MAX),
        completion_tokens: u32::try_from(output.unwrap_or(0)).unwrap_or(u32::MAX),
        ..TokenUsage::default()
    })
}

fn resolve_finish_reason(event_type: &str, response: &Value, has_tools: bool) -> String {
    if has_tools {
        return "tool_calls".to_owned();
    }
    if event_type == "response.incomplete" {
        let reason = response
            .get("incomplete_details")
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or("");
        return match reason {
            "max_output_tokens" => "length".to_owned(),
            "content_filter" => "content_filter".to_owned(),
            _ => "incomplete".to_owned(),
        };
    }
    "stop".to_owned()
}

fn item_key_from_event(event: &Value) -> Option<String> {
    if let Some(id) = non_empty_str(event.get("item_id")) {
        return Some(id.to_owned());
    }
    event
        .get("output_index")
        .and_then(Value::as_u64)
        .map(|i| format!("idx:{i}"))
}

fn event_output_index(event: &Value, fallback: usize) -> usize {
    event
        .get("output_index")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(fallback)
}

fn resolve_tool_index(event: &Value, acc: &SseAccumulator) -> usize {
    if let Some(idx) = event
        .get("output_index")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
    {
        return idx;
    }
    if let Some(item_id) = non_empty_str(event.get("item_id"))
        && let Some(&idx) = acc.tool_index_by_item_id.get(item_id)
    {
        return idx;
    }
    acc.tool_calls_by_index.len()
}

fn truncated_stream_error(message: &str) -> VendorError {
    VendorError::HttpStatus {
        status: 502,
        code: CODEX_STREAM_TRUNCATED_CODE.to_owned(),
        message: message.to_owned(),
        retry_after_secs: None,
    }
}

fn classify_sse_terminal_error(
    event: &Value,
    account: &AccountRecord,
    now_secs: i64,
) -> VendorError {
    let err_obj = event
        .get("response")
        .and_then(|r| r.get("error"))
        .or_else(|| event.get("error"))
        .unwrap_or(event);
    let status = resolve_terminal_error_status(err_obj);
    let wrapped = json!({ "error": err_obj });
    let body = serde_json::to_vec(&wrapped).unwrap_or_default();
    classify_codex_http_error(status, &[], &body, account, now_secs)
}

fn resolve_terminal_error_status(err_obj: &Value) -> u16 {
    for key in ["status_code", "status"] {
        if let Some(code) = err_obj.get(key).and_then(Value::as_u64)
            && (400..=599).contains(&code)
            && let Ok(status) = u16::try_from(code)
        {
            return status;
        }
    }
    let err_type = lower_trimmed_str(err_obj.get("type"));
    let err_code = lower_trimmed_str(err_obj.get("code"));
    match (err_type.as_str(), err_code.as_str()) {
        (_, "cyber_policy") => 400,
        ("not_found_error", _) | (_, "not_found" | "model_not_found") => 404,
        ("authentication_error", _) | (_, "invalid_api_key" | "unauthorized") => 401,
        ("permission_error", _) | (_, "forbidden" | "permission_denied") => 403,
        ("rate_limit_error" | "usage_limit_reached", _) | (_, "rate_limit_exceeded") => 429,
        ("invalid_request_error" | "bad_request_error", _) => 400,
        _ => 502,
    }
}

pub fn classify_codex_http_error(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    account: &AccountRecord,
    now_secs: i64,
) -> VendorError {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let (raw_type, raw_code, raw_message) = extract_error_fields(parsed.as_ref(), body, status);
    let secrets = [
        account.grant.access_token.expose(),
        account.grant.refresh_token.expose(),
    ];
    let message = sanitize_error_message(&raw_message, &secrets);
    if is_usage_limit_error(&raw_type) {
        let retry = parsed
            .as_ref()
            .and_then(|v| parse_usage_limit_reset_secs(v, now_secs))
            .or_else(|| parse_retry_after_header(headers));
        return VendorError::HttpStatus {
            status: 429,
            code: "usage_limit_reached".to_owned(),
            message,
            retry_after_secs: retry,
        };
    }
    if let Some(cap_code) = detect_capacity_error_code(&raw_type, &raw_code, &raw_message) {
        return VendorError::HttpStatus {
            status: 429,
            code: cap_code.to_owned(),
            message,
            retry_after_secs: parse_retry_after_header(headers),
        };
    }
    let normalized_code = normalize_error_code(status, &raw_type, &raw_code, &raw_message);
    let retry_after_secs = if status == 429 {
        parse_retry_after_header(headers)
    } else {
        None
    };
    VendorError::HttpStatus {
        status,
        code: normalized_code,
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
    let err = root
        .get("error")
        .filter(|v| v.is_object())
        .or_else(|| {
            root.get("body")
                .and_then(|b| b.get("error"))
                .filter(|v| v.is_object())
        })
        .unwrap_or(root);
    let err_type = lower_trimmed_str(err.get("type").or_else(|| root.get("error_type")));
    let mut err_code = lower_trimmed_str(err.get("code").or_else(|| root.get("code")));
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

fn is_usage_limit_error(err_type: &str) -> bool {
    err_type.eq_ignore_ascii_case("usage_limit_reached")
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
        || err_code == "context_length_exceeded"
        || err_code == "context_too_large"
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

fn parse_usage_limit_reset_secs(root: &Value, now_secs: i64) -> Option<u64> {
    let candidates = [
        root.get("error"),
        Some(root),
        root.get("body").and_then(|b| b.get("error")),
    ];
    for candidate in candidates.into_iter().flatten() {
        if !lower_trimmed_str(candidate.get("type")).eq_ignore_ascii_case("usage_limit_reached") {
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

fn parse_retry_after_header(headers: &[(String, String)]) -> Option<u64> {
    headers
        .iter()
        .rev()
        .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
        .and_then(|(_, v)| v.trim().parse::<u64>().ok())
        .filter(|&secs| secs > 0)
}

fn classify_codex_refresh_error(
    status: u16,
    body: &[u8],
    account: &AccountRecord,
) -> VendorError {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let (_, code, raw_msg) = extract_error_fields(parsed.as_ref(), body, status);
    let secrets = [
        account.grant.access_token.expose(),
        account.grant.refresh_token.expose(),
    ];
    let message = sanitize_error_message(&raw_msg, &secrets);
    let raw_lower = format!("{} {}", code, raw_msg.to_ascii_lowercase());
    let is_permanent = status == 401
        || [
            "refresh_token_reused",
            "refresh_token_expired",
            "refresh_token_invalidated",
            "token_revoked",
            "invalid_grant",
            "invalid_client",
        ]
        .iter()
        .any(|needle| raw_lower.contains(needle));
    if is_permanent {
        return VendorError::InvalidGrant {
            permanent: true,
            message,
        };
    }
    VendorError::HttpStatus {
        status,
        code: if code.is_empty() {
            format!("refresh_http_{status}")
        } else {
            code
        },
        message,
        retry_after_secs: None,
    }
}

fn classify_oauth_exchange_error(status: u16, body: &[u8], secrets: &[&str]) -> VendorError {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let (_, code, raw_msg) = extract_error_fields(parsed.as_ref(), body, status);
    let message = sanitize_error_message(&raw_msg, secrets);
    if status == 401 || code == "invalid_grant" || code == "invalid_client" {
        return VendorError::InvalidGrant {
            permanent: true,
            message,
        };
    }
    VendorError::HttpStatus {
        status,
        code: if code.is_empty() {
            format!("oauth_http_{status}")
        } else {
            code
        },
        message,
        retry_after_secs: None,
    }
}

fn sanitize_error_message(raw: &str, secrets: &[&str]) -> String {
    let mut cleaned = raw.trim().replace(['\r', '\n'], " ");
    for secret in secrets {
        if !secret.is_empty() && cleaned.contains(secret) {
            cleaned = cleaned.replace(secret, "[REDACTED]");
        }
    }
    if cleaned.len() > MAX_ERROR_MESSAGE_LEN {
        let mut end = MAX_ERROR_MESSAGE_LEN;
        while end > 0 && !cleaned.is_char_boundary(end) {
            end -= 1;
        }
        cleaned.truncate(end);
    }
    if cleaned.is_empty() {
        "upstream error".to_owned()
    } else {
        cleaned
    }
}

#[derive(Deserialize)]
struct OAuthTokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    id_token: String,
    #[serde(default)]
    expires_in: i64,
}

fn parse_refresh_response(
    body: &[u8],
    account: &AccountRecord,
    now_secs: i64,
) -> Result<RefreshOutcome, VendorError> {
    let token_resp: OAuthTokenResponse = serde_json::from_slice(body)
        .map_err(|_| VendorError::Other("failed to parse codex refresh response".to_owned()))?;
    if token_resp.access_token.trim().is_empty() {
        return Err(VendorError::Other(
            "codex refresh response missing access_token".to_owned(),
        ));
    }
    let refresh_token = if token_resp.refresh_token.trim().is_empty() {
        account.grant.refresh_token.clone()
    } else {
        SecretString::new(token_resp.refresh_token)
    };
    let expires_at = now_secs.saturating_add(token_resp.expires_in.max(0));
    let claims = parse_jwt_claims(&token_resp.id_token).ok();
    let update = CodexMetadataUpdate {
        chatgpt_account_id: claims
            .as_ref()
            .map(|c| c.chatgpt_account_id.clone())
            .filter(|s| !s.is_empty()),
        email: claims
            .as_ref()
            .map(|c| c.email.clone())
            .filter(|s| !s.is_empty()),
        plan_type: claims
            .as_ref()
            .map(|c| c.plan_type.clone())
            .filter(|s| !s.is_empty()),
        id_token: (!token_resp.id_token.trim().is_empty()).then_some(token_resp.id_token),
    };
    let merged_meta = merge_codex_metadata(&account.vendor_meta_json, &update);
    Ok(RefreshOutcome {
        grant: TokenGrant {
            access_token: SecretString::new(token_resp.access_token),
            refresh_token,
            expires_at,
        },
        vendor_meta_json: Some(merged_meta),
    })
}

fn parse_exchange_response(body: &[u8], now_secs: i64) -> Result<ExchangeOAuthRes, VendorError> {
    let token_resp: OAuthTokenResponse = serde_json::from_slice(body)
        .map_err(|_| VendorError::Other("failed to parse codex token exchange response".to_owned()))?;
    if token_resp.access_token.trim().is_empty() {
        return Err(VendorError::Other(
            "codex token exchange missing access_token".to_owned(),
        ));
    }
    if token_resp.refresh_token.trim().is_empty() {
        return Err(VendorError::Other(
            "codex token exchange missing refresh_token".to_owned(),
        ));
    }
    let claims = parse_jwt_claims(&token_resp.id_token).unwrap_or_default();
    let identity = if !claims.email.is_empty() {
        claims.email.clone()
    } else {
        claims.chatgpt_account_id.clone()
    };
    if identity.trim().is_empty() {
        return Err(VendorError::Other(
            "codex token exchange missing account identity".to_owned(),
        ));
    }
    let label = identity.clone();
    let update = CodexMetadataUpdate {
        chatgpt_account_id: (!claims.chatgpt_account_id.is_empty())
            .then_some(claims.chatgpt_account_id),
        email: (!claims.email.is_empty()).then_some(claims.email),
        plan_type: Some(if claims.plan_type.is_empty() {
            CODEX_DEFAULT_PLAN_TYPE.to_owned()
        } else {
            claims.plan_type
        }),
        id_token: (!token_resp.id_token.trim().is_empty()).then_some(token_resp.id_token),
    };
    let vendor_meta_json = merge_codex_metadata("{}", &update);
    Ok(ExchangeOAuthRes {
        identity,
        label,
        grant: TokenGrant {
            access_token: SecretString::new(token_resp.access_token),
            refresh_token: SecretString::new(token_resp.refresh_token),
            expires_at: now_secs.saturating_add(token_resp.expires_in.max(0)),
        },
        vendor_meta_json,
    })
}

pub fn merge_codex_metadata(existing_meta_json: &str, incoming: &CodexMetadataUpdate) -> String {
    let mut map = serde_json::from_str::<Value>(existing_meta_json)
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    map.remove("access_token");
    map.remove("refresh_token");
    if let Some(account_id) = non_empty_opt(incoming.chatgpt_account_id.as_deref()) {
        map.insert(
            "chatgpt_account_id".to_owned(),
            Value::String(account_id.to_owned()),
        );
        map.insert("account_id".to_owned(), Value::String(account_id.to_owned()));
    } else if let Some(existing_id) = resolve_chatgpt_account_id(existing_meta_json) {
        map.insert(
            "chatgpt_account_id".to_owned(),
            Value::String(existing_id.clone()),
        );
        map.insert("account_id".to_owned(), Value::String(existing_id));
    }
    if let Some(email) = non_empty_opt(incoming.email.as_deref()) {
        map.insert("email".to_owned(), Value::String(email.to_owned()));
    }
    if let Some(plan) = non_empty_opt(incoming.plan_type.as_deref()) {
        map.insert("plan_type".to_owned(), Value::String(plan.to_owned()));
    }
    if let Some(id_token) = non_empty_opt(incoming.id_token.as_deref()) {
        map.insert("id_token".to_owned(), Value::String(id_token.to_owned()));
    }
    Value::Object(map).to_string()
}

pub fn resolve_chatgpt_account_id(vendor_meta_json: &str) -> Option<String> {
    let root = serde_json::from_str::<Value>(vendor_meta_json).ok()?;
    if let Some(id) = non_empty_str(root.get("chatgpt_account_id")) {
        return Some(id.to_owned());
    }
    if let Some(id) = non_empty_str(root.get("account_id")) {
        return Some(id.to_owned());
    }
    let id_token = non_empty_str(root.get("id_token"))?;
    let claims = parse_jwt_claims(id_token).ok()?;
    (!claims.chatgpt_account_id.is_empty()).then_some(claims.chatgpt_account_id)
}

pub fn parse_jwt_claims(token: &str) -> Result<CodexJwtClaims, VendorError> {
    let mut parts = token.split('.');
    let _header = parts
        .next()
        .ok_or_else(|| VendorError::Other("invalid JWT format".to_owned()))?;
    let payload_b64 = parts
        .next()
        .ok_or_else(|| VendorError::Other("invalid JWT format".to_owned()))?;
    let _sig = parts
        .next()
        .ok_or_else(|| VendorError::Other("invalid JWT format".to_owned()))?;
    if parts.next().is_some() {
        return Err(VendorError::Other("invalid JWT format".to_owned()));
    }
    let payload_bytes = base64url_decode(payload_b64)
        .map_err(|_| VendorError::Other("invalid JWT base64 payload".to_owned()))?;
    let root: Value = serde_json::from_slice(&payload_bytes)
        .map_err(|_| VendorError::Other("invalid JWT JSON payload".to_owned()))?;
    let auth_info = root.get("https://api.openai.com/auth");
    let email = non_empty_str(root.get("email")).unwrap_or("").to_owned();
    let chatgpt_account_id = auth_info
        .and_then(|a| non_empty_str(a.get("chatgpt_account_id")))
        .unwrap_or("")
        .to_owned();
    let plan_type = auth_info
        .and_then(|a| non_empty_str(a.get("chatgpt_plan_type")))
        .unwrap_or(CODEX_DEFAULT_PLAN_TYPE)
        .to_owned();
    Ok(CodexJwtClaims {
        email,
        chatgpt_account_id,
        plan_type,
    })
}

pub fn parse_codex_usage_response(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    now_secs: i64,
) -> Result<QuotaReading, VendorError> {
    if (300..400).contains(&status) {
        return Err(VendorError::HttpStatus {
            status,
            code: "redirect_disallowed".to_owned(),
            message: "codex usage endpoint redirected".to_owned(),
            retry_after_secs: None,
        });
    }
    if status == 429 {
        return Err(VendorError::HttpStatus {
            status: 429,
            code: "rate_limited".to_owned(),
            message: "codex usage endpoint rate limited".to_owned(),
            retry_after_secs: parse_retry_after_header(headers),
        });
    }
    if status != 200 {
        return Err(VendorError::HttpStatus {
            status,
            code: "usage_unreachable".to_owned(),
            message: format!("codex usage endpoint returned status {status}"),
            retry_after_secs: None,
        });
    }
    let root: Value = serde_json::from_slice(body)
        .map_err(|_| VendorError::Other("invalid codex usage JSON".to_owned()))?;
    Ok(parse_codex_usage_json(&root, now_secs))
}

pub fn parse_codex_usage_json(root: &Value, now_secs: i64) -> QuotaReading {
    let mut windows = Vec::new();
    let mut seen = HashSet::new();
    if let Some(rate_limit) = root.get("rate_limit") {
        collect_codex_limit_windows(rate_limit, None, now_secs, &mut windows, &mut seen);
    }
    if let Some(additional) = root.get("additional_rate_limits") {
        collect_additional_limits(additional, now_secs, &mut windows, &mut seen);
    }
    QuotaReading {
        observed_at: now_secs,
        windows,
        balance: BalanceState::Subscription,
    }
}

fn collect_additional_limits(
    additional: &Value,
    now_secs: i64,
    windows: &mut Vec<QuotaWindow>,
    seen: &mut HashSet<(Option<String>, i64)>,
) {
    match additional {
        Value::Array(items) => {
            for item in items {
                let scope = non_empty_str(item.get("limit_name"))
                    .or_else(|| non_empty_str(item.get("metered_feature")));
                if let (Some(scope), Some(limit)) = (scope, item.get("rate_limit")) {
                    collect_codex_limit_windows(limit, Some(scope), now_secs, windows, seen);
                }
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                let scope = non_empty_str(item.get("limit_name"))
                    .or_else(|| non_empty_str(item.get("metered_feature")))
                    .or_else(|| (!key.trim().is_empty()).then_some(key.trim()));
                if let (Some(scope), Some(limit)) = (scope, item.get("rate_limit")) {
                    collect_codex_limit_windows(limit, Some(scope), now_secs, windows, seen);
                }
            }
        }
        _ => {}
    }
}

fn collect_codex_limit_windows(
    limit: &Value,
    scope: Option<&str>,
    now_secs: i64,
    windows: &mut Vec<QuotaWindow>,
    seen: &mut HashSet<(Option<String>, i64)>,
) {
    for key in ["primary_window", "secondary_window"] {
        let Some(win) = limit.get(key) else {
            continue;
        };
        let Some(used_percent) = parse_percent(win.get("used_percent")) else {
            continue;
        };
        let window_secs = win
            .get("limit_window_seconds")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let raw_reset = parse_timestamp_secs(win.get("reset_at")).or_else(|| {
            win.get("reset_after_seconds")
                .and_then(Value::as_i64)
                .filter(|&s| s > 0)
                .map(|s| now_secs.saturating_add(s))
        });
        let reset_at = raw_reset.filter(|&r| is_reset_possible(r, window_secs, now_secs));
        let model = scope.map(str::to_owned);
        let dedup_key = (model.clone(), window_secs);
        if seen.insert(dedup_key) {
            windows.push(QuotaWindow {
                model,
                window_secs,
                used_percent,
                reset_at,
            });
        }
    }
}

fn parse_percent(val: Option<&Value>) -> Option<f64> {
    let parsed = match val? {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (parsed.is_finite() && parsed >= 0.0).then_some(parsed)
}

fn parse_timestamp_secs(val: Option<&Value>) -> Option<i64> {
    match val? {
        Value::Number(n) => {
            let raw = n.as_i64()?;
            if raw <= 0 {
                return None;
            }
            if raw >= UNIX_MILLIS_THRESHOLD {
                Some(raw / 1000)
            } else {
                Some(raw)
            }
        }
        Value::String(s) => parse_rfc3339_secs(s.trim()),
        _ => None,
    }
}

fn is_reset_possible(reset_at: i64, window_secs: i64, now_secs: i64) -> bool {
    if reset_at <= now_secs {
        return false;
    }
    let longest = if window_secs > 0 {
        window_secs
            .saturating_add(window_secs / 10)
            .saturating_add(60)
    } else {
        MAX_RESET_HORIZON_SECS
    };
    reset_at.saturating_sub(now_secs) <= longest
}

fn parse_rfc3339_secs(s: &str) -> Option<i64> {
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':' || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let minute: i64 = s.get(14..16)?.parse().ok()?;
    let second: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let tz_part = skip_fractional_seconds(s.get(19..)?)?;
    let offset_secs = parse_tz_offset_secs(tz_part)?;
    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?
        .checked_sub(offset_secs)?;
    Some(secs)
}

fn skip_fractional_seconds(rest: &str) -> Option<&str> {
    if let Some(after_dot) = rest.strip_prefix('.') {
        let idx = after_dot
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after_dot.len());
        if idx == 0 {
            return None;
        }
        return after_dot.get(idx..);
    }
    Some(rest)
}

fn parse_tz_offset_secs(tz: &str) -> Option<i64> {
    if tz == "Z" || tz == "z" {
        return Some(0);
    }
    if tz.len() != 6 || tz.as_bytes()[3] != b':' {
        return None;
    }
    let sign = match tz.as_bytes()[0] {
        b'+' => 1_i64,
        b'-' => -1_i64,
        _ => return None,
    };
    let hours: i64 = tz.get(1..3)?.parse().ok()?;
    let mins: i64 = tz.get(4..6)?.parse().ok()?;
    if hours > 23 || mins > 59 {
        return None;
    }
    Some(sign * (hours * 3600 + mins * 60))
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn normalize_redirect_uri(uri: &str) -> &str {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        CODEX_DEFAULT_REDIRECT_URI
    } else {
        trimmed
    }
}

pub fn build_codex_auth_url(
    auth_url: &str,
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    code_challenge: &str,
) -> String {
    let query = encode_form_pairs(&[
        ("client_id", client_id),
        ("response_type", "code"),
        ("redirect_uri", redirect_uri),
        ("scope", "openid email profile offline_access"),
        ("state", state),
        ("code_challenge", code_challenge),
        ("code_challenge_method", "S256"),
        ("prompt", "login"),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
    ]);
    format!("{auth_url}?{query}")
}

fn encode_form_pairs(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (idx, (k, v)) in pairs.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        percent_encode_into(k, &mut out);
        out.push('=');
        percent_encode_into(v, &mut out);
    }
    out
}

fn percent_encode_into(input: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0f)]));
        }
    }
}

fn generate_pkce_verifier() -> Result<String, VendorError> {
    let mut bytes = [0_u8; 96];
    let mut file = File::open("/dev/urandom")
        .map_err(|_| VendorError::Other("failed to open entropy source".to_owned()))?;
    file.read_exact(&mut bytes)
        .map_err(|_| VendorError::Other("failed to read random bytes".to_owned()))?;
    Ok(base64url_encode(&bytes))
}

pub fn compute_pkce_s256_challenge(verifier: &str) -> String {
    let digest = sha256(verifier.as_bytes());
    base64url_encode(&digest)
}

pub fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
        let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
        out.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(TABLE[((n >> 6) & 0x3f) as usize]));
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[(n & 0x3f) as usize]));
        }
    }
    out
}

pub fn base64url_decode(input: &str) -> Result<Vec<u8>, &'static str> {
    let stripped = input.trim_end_matches('=');
    let mut out = Vec::with_capacity((stripped.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in stripped.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return Err("invalid base64url character"),
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

const SHA256_K: [u32; 64] = [
    0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4,
    0xab1c_5ed5, 0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe,
    0x9bdc_06a7, 0xc19b_f174, 0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f,
    0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da, 0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
    0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967, 0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc,
    0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85, 0xa2bf_e8a1, 0xa81a_664b,
    0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070, 0x19a4_c116,
    0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
    0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7,
    0xc671_78f2,
];

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a, 0x510e_527f, 0x9b05_688c, 0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for block in padded.as_chunks::<64>().0 {
        sha256_compress(&mut h, block);
    }
    let mut out = [0_u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn sha256_compress(h: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0_u32; 64];
    for (word, chunk) in w.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for (&k, &word) in SHA256_K.iter().zip(w.iter()) {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(k)
            .wrapping_add(word);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    let delta = [a, b, c, d, e, f, g, hh];
    for (slot, add) in h.iter_mut().zip(delta) {
        *slot = slot.wrapping_add(add);
    }
}

fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn non_empty_opt(val: Option<&str>) -> Option<&str> {
    val.map(str::trim).filter(|s| !s.is_empty())
}

fn lower_trimmed_str(val: Option<&Value>) -> String {
    val.and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "codex_tests.rs"]
mod tests;
