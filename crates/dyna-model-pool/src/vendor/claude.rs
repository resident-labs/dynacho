use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use nacho_contracts::llm::{ChatMessage, CompleteReq, CompleteRes, TokenUsage, ToolCall};
use nacho_kernel::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::http_client::{
    DEFAULT_MAX_BODY_BYTES, HttpClientError, HttpMethod, HttpRequest, HttpResponse, HttpTransport,
    OrderedHeaders, PoolHttpClient, RedirectMode, USAGE_MAX_BODY_BYTES,
};
use crate::quota::{BalanceState, QuotaReading, QuotaWindow, now_unix_secs};
use crate::store::{AccountRecord, SecretString, TokenGrant, Vendor};
use crate::vendor::{
    ErrorClassification, ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq,
    StartOAuthRes, VendorAdapter, VendorError,
};

pub const CLAUDE_API_BASE: &str = "https://api.anthropic.com";
pub const CLAUDE_MESSAGES_PATH: &str = "/v1/messages?beta=true";
pub const CLAUDE_OAUTH_AUTH_URL: &str = "https://claude.ai/oauth/authorize";
pub const CLAUDE_OAUTH_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
pub const CLAUDE_OAUTH_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
pub const CLAUDE_OAUTH_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
pub const CLAUDE_OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub const CLAUDE_OAUTH_SCOPE: &str =
    "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
pub const CLAUDE_CODE_VERSION: &str = "2.1.321";
pub const CLAUDE_SDK_VERSION: &str = "0.128.0";
pub const CLAUDE_FINGERPRINT_SALT: &str = "59cf53e54c78";
pub const CLAUDE_CCH_SEED: u64 = 0x4D65_9218_E32A_3268;
pub const CLAUDE_USAGE_BETA: &str = "oauth-2025-04-20";
pub const CLAUDE_MCP_ALIAS_PREFIX: &str = "mcp__dyna__";
pub const CLAUDE_LOW_CREDIT_COOLDOWN_SECS: u64 = 30 * 60;
const CLAUDE_TOOL_ALIAS_LIMIT: usize = 1024;
const CLAUDE_FIVE_HOUR_SECS: i64 = 18_000;
const CLAUDE_SEVEN_DAY_SECS: i64 = 604_800;
const CLAUDE_DEFAULT_MAX_TOKENS: u32 = 16_384;

static ENTROPY_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeVendorMeta {
    #[serde(default)]
    pub account_uuid: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub organization_uuid: String,
    #[serde(default)]
    pub organization_name: String,
    #[serde(default)]
    pub claude_device_ids: Vec<String>,
}

impl ClaudeVendorMeta {
    pub fn from_json(raw: &str) -> Self {
        serde_json::from_str(raw).unwrap_or_default()
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_owned())
    }

    pub fn ensure_device_id(&mut self, seed: &str) -> String {
        self.claude_device_ids.retain(|id| is_valid_device_id(id));
        if let Some(first) = self.claude_device_ids.first() {
            return first.clone();
        }
        let generated = deterministic_hex_64(&format!("device|{seed}"));
        self.claude_device_ids.push(generated.clone());
        generated
    }

    pub fn ensure_account_uuid(&mut self, seed: &str) -> String {
        if !self.account_uuid.trim().is_empty() {
            return self.account_uuid.clone();
        }
        let uuid = stable_uuid_v4(&format!("claude-account|{seed}"));
        self.account_uuid = uuid.clone();
        uuid
    }
}

#[derive(Default)]
pub struct ToolAliasStore {
    inner: Mutex<ToolAliasInner>,
}

#[derive(Default)]
struct ToolAliasInner {
    entries: HashMap<String, HashMap<String, String>>,
    order: VecDeque<String>,
}

impl ToolAliasStore {
    pub fn load(&self, key: &str) -> Option<HashMap<String, String>> {
        let guard = self.inner.lock().ok()?;
        guard.entries.get(key).cloned()
    }

    pub fn save(&self, key: String, aliases: HashMap<String, String>) {
        if key.is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if !guard.entries.contains_key(&key) {
            guard.order.push_back(key.clone());
        }
        guard.entries.insert(key, aliases);
        while guard.order.len() > CLAUDE_TOOL_ALIAS_LIMIT {
            if let Some(oldest) = guard.order.pop_front() {
                guard.entries.remove(&oldest);
            }
        }
    }
}

pub struct ClaudeAdapter {
    transport: Arc<dyn HttpTransport>,
    api_base: String,
    token_url: String,
    profile_url: String,
    usage_url: String,
    tool_aliases: ToolAliasStore,
}

impl ClaudeAdapter {
    pub fn new() -> Result<Self, HttpClientError> {
        let client = PoolHttpClient::claude_default()?;
        Ok(Self::with_transport(Arc::new(client)))
    }

    pub fn with_transport(transport: Arc<dyn HttpTransport>) -> Self {
        Self {
            transport,
            api_base: CLAUDE_API_BASE.to_owned(),
            token_url: CLAUDE_OAUTH_TOKEN_URL.to_owned(),
            profile_url: CLAUDE_OAUTH_PROFILE_URL.to_owned(),
            usage_url: CLAUDE_OAUTH_USAGE_URL.to_owned(),
            tool_aliases: ToolAliasStore::default(),
        }
    }

    pub fn with_endpoints(
        transport: Arc<dyn HttpTransport>,
        api_base: impl Into<String>,
        token_url: impl Into<String>,
        profile_url: impl Into<String>,
        usage_url: impl Into<String>,
    ) -> Self {
        Self {
            transport,
            api_base: api_base.into(),
            token_url: token_url.into(),
            profile_url: profile_url.into(),
            usage_url: usage_url.into(),
            tool_aliases: ToolAliasStore::default(),
        }
    }

    pub fn tool_aliases(&self) -> &ToolAliasStore {
        &self.tool_aliases
    }

    pub async fn fetch_profile(
        &self,
        access_token: &SecretString,
    ) -> Result<ClaudeVendorMeta, VendorError> {
        let mut headers = OrderedHeaders::new();
        headers.push("Accept", "application/json, text/plain, */*");
        headers.push("Authorization", format!("Bearer {}", access_token.expose()));
        headers.push("User-Agent", "axios/1.15.2");
        headers.push("anthropic-beta", CLAUDE_USAGE_BETA);
        let resp = self
            .transport
            .send(HttpRequest {
                method: HttpMethod::Get,
                url: self.profile_url.clone(),
                headers,
                body: Vec::new(),
                redirect: RedirectMode::None,
                max_body_bytes: USAGE_MAX_BODY_BYTES,
            })
            .await
            .map_err(http_to_vendor_err)?;
        if resp.status != 200 {
            return Err(VendorError::HttpStatus {
                status: resp.status,
                code: "profile_error".to_owned(),
                message: format!("profile request returned status {}", resp.status),
                retry_after_secs: resp.retry_after_secs(),
            });
        }
        parse_profile_response(&resp.body)
    }

    async fn execute_complete(
        &self,
        account: &AccountRecord,
        req: CompleteReq,
    ) -> Result<CompleteRes, VendorError> {
        let mut meta = ClaudeVendorMeta::from_json(&account.vendor_meta_json);
        let seed = if account.identity.is_empty() {
            account.id.as_str()
        } else {
            account.identity.as_str()
        };
        let device_id = meta.ensure_device_id(seed);
        let account_uuid = meta.ensure_account_uuid(seed);
        let session_id = req
            .stream_session_id
            .clone()
            .unwrap_or_else(|| stable_uuid_v4(&format!("session|{seed}")));
        let (mut payload, has_mid_sys) =
            build_messages_payload(&req, &device_id, &account_uuid, &session_id);
        let reverse_map = apply_tool_aliasing(&mut payload, Some(&session_id), &self.tool_aliases);
        apply_cache_control_rules(&mut payload, true);
        let raw = serde_json::to_vec(&payload)
            .map_err(|e| VendorError::Other(format!("serialize messages body: {e}")))?;
        let signed = sign_anthropic_messages_body(&raw)?;
        let headers = build_claude_headers(
            account.grant.access_token.expose(),
            &session_id,
            has_mid_sys,
            &stable_uuid_v4(&format!("req|{session_id}|{}", next_entropy())),
        );
        let resp = self
            .transport
            .send(HttpRequest {
                method: HttpMethod::Post,
                url: format!("{}{CLAUDE_MESSAGES_PATH}", self.api_base),
                headers,
                body: signed,
                redirect: RedirectMode::Default,
                max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            })
            .await
            .map_err(http_to_vendor_err)?;
        if !(200..300).contains(&resp.status) {
            return Err(parse_claude_http_error(&req.config.model, &resp));
        }
        let is_sse = resp
            .header_ci("content-type")
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
        if is_sse {
            parse_claude_sse_response(&resp.body, &reverse_map)
        } else {
            parse_claude_json_response(&resp.body, &reverse_map)
        }
    }

    async fn execute_refresh(
        &self,
        account: &AccountRecord,
    ) -> Result<RefreshOutcome, VendorError> {
        let body = serde_json::to_vec(&json!({
            "grant_type": "refresh_token",
            "refresh_token": account.grant.refresh_token.expose(),
            "client_id": CLAUDE_OAUTH_CLIENT_ID,
            "scope": CLAUDE_OAUTH_SCOPE,
        }))
        .map_err(|e| VendorError::Other(e.to_string()))?;
        let resp = self.send_token_request(body).await?;
        if resp.status != 200 {
            return Err(parse_oauth_token_error(&resp));
        }
        let mut parsed = parse_token_response(&resp.body, Some(&account.grant.refresh_token))?;
        let mut meta = ClaudeVendorMeta::from_json(&account.vendor_meta_json);
        if let Ok(profile) = self.fetch_profile(&parsed.grant.access_token).await {
            merge_profile_into_meta(&mut meta, &profile);
        }
        meta.ensure_device_id(&account.id);
        parsed.vendor_meta_json = Some(meta.to_json());
        Ok(parsed)
    }

    async fn execute_fetch_usage(
        &self,
        account: &AccountRecord,
    ) -> Result<QuotaReading, VendorError> {
        let mut headers = OrderedHeaders::new();
        headers.push("Accept", "application/json, text/plain, */*");
        headers.push(
            "Authorization",
            format!("Bearer {}", account.grant.access_token.expose()),
        );
        headers.push("User-Agent", "axios/1.15.2");
        headers.push("anthropic-beta", CLAUDE_USAGE_BETA);
        let resp = self
            .transport
            .send(HttpRequest {
                method: HttpMethod::Get,
                url: self.usage_url.clone(),
                headers,
                body: Vec::new(),
                redirect: RedirectMode::None,
                max_body_bytes: USAGE_MAX_BODY_BYTES,
            })
            .await
            .map_err(http_to_vendor_err)?;
        if resp.status != 200 {
            return Err(VendorError::HttpStatus {
                status: resp.status,
                code: "usage_error".to_owned(),
                message: format!("usage endpoint returned status {}", resp.status),
                retry_after_secs: resp.retry_after_secs(),
            });
        }
        parse_claude_usage_response(&resp.body, now_unix_secs())
    }

    async fn execute_exchange_oauth(
        &self,
        req: ExchangeOAuthReq,
    ) -> Result<ExchangeOAuthRes, VendorError> {
        let body = serde_json::to_vec(&json!({
            "grant_type": "authorization_code",
            "code": req.code.expose(),
            "redirect_uri": req.redirect_uri,
            "client_id": CLAUDE_OAUTH_CLIENT_ID,
            "code_verifier": req.pkce_verifier.expose(),
        }))
        .map_err(|e| VendorError::Other(e.to_string()))?;
        let resp = self.send_token_request(body).await?;
        if resp.status != 200 {
            return Err(parse_oauth_token_error(&resp));
        }
        let outcome = parse_token_response(&resp.body, None)?;
        let mut meta = self
            .fetch_profile(&outcome.grant.access_token)
            .await
            .unwrap_or_default();
        let identity = if !meta.email.is_empty() {
            meta.email.clone()
        } else {
            meta.ensure_account_uuid("oauth-exchange")
        };
        meta.ensure_device_id(&identity);
        let label = meta.email.clone();
        Ok(ExchangeOAuthRes {
            identity,
            label,
            grant: outcome.grant,
            vendor_meta_json: meta.to_json(),
        })
    }

    async fn send_token_request(&self, body: Vec<u8>) -> Result<HttpResponse, VendorError> {
        let mut headers = OrderedHeaders::new();
        headers.push("Accept", "application/json, text/plain, */*");
        headers.push("Content-Type", "application/json");
        headers.push("User-Agent", "axios/1.15.2");
        self.transport
            .send(HttpRequest {
                method: HttpMethod::Post,
                url: self.token_url.clone(),
                headers,
                body,
                redirect: RedirectMode::None,
                max_body_bytes: USAGE_MAX_BODY_BYTES,
            })
            .await
            .map_err(http_to_vendor_err)
    }
}

impl VendorAdapter for ClaudeAdapter {
    fn vendor_id(&self) -> Vendor {
        Vendor::Claude
    }

    fn complete<'a>(
        &'a self,
        account: &'a AccountRecord,
        req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        Box::pin(self.execute_complete(account, req))
    }

    fn refresh<'a>(
        &'a self,
        account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>> {
        Box::pin(self.execute_refresh(account))
    }

    fn fetch_usage<'a>(
        &'a self,
        account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<QuotaReading, VendorError>> {
        Box::pin(self.execute_fetch_usage(account))
    }

    fn start_oauth<'a>(
        &'a self,
        req: StartOAuthReq,
    ) -> BoxFuture<'a, Result<StartOAuthRes, VendorError>> {
        Box::pin(async move { build_claude_oauth_start(req) })
    }

    fn exchange_oauth<'a>(
        &'a self,
        req: ExchangeOAuthReq,
    ) -> BoxFuture<'a, Result<ExchangeOAuthRes, VendorError>> {
        Box::pin(self.execute_exchange_oauth(req))
    }

    fn classify_error(&self, err: &VendorError) -> ErrorClassification {
        classify_claude_error(err)
    }
}

pub fn build_claude_oauth_start(req: StartOAuthReq) -> Result<StartOAuthRes, VendorError> {
    let verifier_raw = generate_pkce_verifier()?;
    let challenge = pkce_challenge(&verifier_raw);
    let auth_url = format!(
        "{CLAUDE_OAUTH_AUTH_URL}?code=true&client_id={CLAUDE_OAUTH_CLIENT_ID}\
         &response_type=code&redirect_uri={}&scope={}&code_challenge={challenge}\
         &code_challenge_method=S256&state={}",
        percent_encode(&req.redirect_uri),
        percent_encode(CLAUDE_OAUTH_SCOPE),
        percent_encode(&req.state),
    );
    Ok(StartOAuthRes {
        auth_url,
        pkce_verifier: SecretString::new(verifier_raw),
        state: req.state,
    })
}

pub fn classify_claude_error(err: &VendorError) -> ErrorClassification {
    match err {
        VendorError::InvalidGrant { permanent, message } => ErrorClassification::Quarantine {
            permanent: *permanent,
            reason: message.clone(),
        },
        VendorError::HttpStatus {
            status,
            code,
            message,
            retry_after_secs,
        } => classify_claude_http_status(*status, code, message, *retry_after_secs),
        VendorError::Network(_) => ErrorClassification::Transient,
        VendorError::NotImplemented(_) | VendorError::Other(_) => ErrorClassification::Fatal,
    }
}

fn classify_claude_http_status(
    status: u16,
    code: &str,
    message: &str,
    retry_after_secs: Option<u64>,
) -> ErrorClassification {
    let lower_msg = message.to_ascii_lowercase();
    match status {
        401 => ErrorClassification::Unauthorized,
        429 => {
            let model_scoped = code == "fable_model_rate_limit" || code == "model_rate_limit";
            ErrorClassification::QuotaRefusal {
                retry_after: retry_after_secs.map(Duration::from_secs),
                model_scoped,
            }
        }
        400 if code == "credit_balance_too_low"
            || lower_msg.contains("credit balance is too low") =>
        {
            ErrorClassification::Cooldown {
                duration: Duration::from_secs(CLAUDE_LOW_CREDIT_COOLDOWN_SECS),
                model_scoped: false,
            }
        }
        402 => ErrorClassification::QuotaRefusal {
            retry_after: None,
            model_scoped: false,
        },
        502 if code == "stream_truncated" => ErrorClassification::Fatal,
        500..=599 => ErrorClassification::Transient,
        _ => ErrorClassification::Fatal,
    }
}

pub fn is_fable_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("fable-5-1")
        || lower.contains("fable-5.1")
        || lower.contains("fable-5-2")
        || lower.contains("fable-5.2")
}

pub fn supports_mid_session_system_placement(model: &str) -> bool {
    let norm = model.to_ascii_lowercase().replace('.', "-");
    matches!(
        norm.as_str(),
        "claude-opus-5" | "claude-sonnet-5" | "claude-opus-5-5" | "claude-haiku-5-5"
    )
}

pub fn build_claude_headers(
    access_token: &str,
    session_id: &str,
    include_mid_system_beta: bool,
    request_id: &str,
) -> OrderedHeaders {
    let mut betas = String::from(
        "claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,\
         redact-thinking-2026-02-12,thinking-token-count-2026-05-13,\
         context-management-2025-06-27,prompt-caching-scope-2026-01-05,\
         extended-cache-ttl-2025-04-11",
    );
    if include_mid_system_beta {
        betas.push_str(",mid-conversation-system-2026-04-07");
    }
    let mut headers = OrderedHeaders::new();
    headers.push("Accept", "application/json");
    headers.push("Accept-Encoding", "gzip, deflate, br, zstd");
    headers.push("Authorization", format!("Bearer {access_token}"));
    headers.push("Connection", "keep-alive");
    headers.push("Content-Type", "application/json");
    headers.push(
        "User-Agent",
        format!("claude-cli/{CLAUDE_CODE_VERSION} (external, cli)"),
    );
    headers.push("X-Claude-Code-Session-Id", session_id);
    headers.push("X-Stainless-Arch", "x64");
    headers.push("X-Stainless-Lang", "js");
    headers.push("X-Stainless-OS", "Linux");
    headers.push("X-Stainless-Package-Version", CLAUDE_SDK_VERSION);
    headers.push("X-Stainless-Retry-Count", "0");
    headers.push("X-Stainless-Runtime", "node");
    headers.push("X-Stainless-Runtime-Version", "v22.14.0");
    headers.push("X-Stainless-Timeout", "600");
    headers.push("anthropic-beta", betas);
    headers.push("anthropic-dangerous-direct-browser-access", "true");
    headers.push("anthropic-version", "2023-06-01");
    headers.push("x-app", "cli");
    headers.push("x-client-request-id", request_id);
    headers
}

pub fn compute_fingerprint(message_text: &str, version: &str) -> String {
    let units: Vec<u16> = message_text.encode_utf16().collect();
    let indices = [4_usize, 7, 20];
    let mut sampled = [b'0' as u16; 3];
    for (slot, &idx) in indices.iter().enumerate() {
        if let Some(&unit) = units.get(idx) {
            sampled[slot] = unit;
        }
    }
    let sampled_str: String = char::decode_utf16(sampled)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    let input = format!("{CLAUDE_FINGERPRINT_SALT}{sampled_str}{version}");
    let digest = Sha256::digest(input.as_bytes());
    let hex_str = bytes_to_lower_hex(&digest);
    hex_str.chars().take(3).collect()
}

pub fn generate_billing_header(version: &str, message_text: &str, entrypoint: &str) -> String {
    let ep = if entrypoint.trim().is_empty() {
        "cli"
    } else {
        entrypoint
    };
    let fp = compute_fingerprint(message_text, version);
    format!("x-anthropic-billing-header: cc_version={version}.{fp}; cc_entrypoint={ep}; cch=00000;")
}

pub fn build_messages_payload(
    req: &CompleteReq,
    device_id: &str,
    account_uuid: &str,
    session_id: &str,
) -> (Value, bool) {
    let keep_mid_sys = supports_mid_session_system_placement(&req.config.model);
    let mut system_blocks: Vec<Value> = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    let mut seen_non_system = false;
    let mut has_mid_sys = false;
    let first_user_text = first_user_message_text(&req.messages);
    let billing = generate_billing_header(CLAUDE_CODE_VERSION, &first_user_text, "cli");
    system_blocks.push(json!({ "type": "text", "text": billing }));

    for msg in &req.messages {
        if msg.role == "system" || msg.role == "developer" {
            if seen_non_system && keep_mid_sys {
                has_mid_sys = true;
                messages.push(json!({ "role": "system", "content": msg.content }));
            } else if !msg.content.trim().is_empty() {
                system_blocks.push(json!({ "type": "text", "text": msg.content }));
            }
            continue;
        }
        seen_non_system = true;
        push_or_merge_claude_message(&mut messages, chat_message_to_claude(msg));
    }

    let mut root = Map::new();
    root.insert("model".to_owned(), Value::String(req.config.model.clone()));
    root.insert(
        "max_tokens".to_owned(),
        Value::from(req.config.max_tokens.unwrap_or(CLAUDE_DEFAULT_MAX_TOKENS)),
    );
    root.insert("system".to_owned(), Value::Array(system_blocks));
    root.insert("messages".to_owned(), Value::Array(messages));
    if !req.tools.is_empty() {
        root.insert("tools".to_owned(), tools_to_claude_json(&req.tools));
    }
    root.insert(
        "metadata".to_owned(),
        json!({
            "user_id": format!("user_{device_id}_account_{account_uuid}_session_{session_id}")
        }),
    );
    root.insert("stream".to_owned(), Value::Bool(false));
    (Value::Object(root), has_mid_sys)
}

fn tools_to_claude_json(tools: &[nacho_contracts::llm::ToolDef]) -> Value {
    Value::Array(
        tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters,
                })
            })
            .collect(),
    )
}

fn push_or_merge_claude_message(messages: &mut Vec<Value>, next: Value) {
    let next_is_user = next.get("role").and_then(Value::as_str) == Some("user");
    let prev_is_user = messages
        .last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        == Some("user");
    if next_is_user
        && prev_is_user
        && let Some(next_blocks) = next.get("content").and_then(Value::as_array)
        && let Some(prev_blocks) = messages
            .last_mut()
            .and_then(|m| m.get_mut("content"))
            .and_then(Value::as_array_mut)
    {
        prev_blocks.extend(next_blocks.iter().cloned());
        return;
    }
    messages.push(next);
}

fn chat_message_to_claude(msg: &ChatMessage) -> Value {
    if msg.role == "tool" {
        let tool_use_id = msg.tool_call_id.clone().unwrap_or_default();
        return json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": msg.content,
            }]
        });
    }
    if msg.role == "assistant" && !msg.tool_calls.is_empty() {
        let mut blocks = Vec::new();
        if !msg.content.is_empty() {
            blocks.push(json!({ "type": "text", "text": msg.content }));
        }
        for call in &msg.tool_calls {
            let input: Value = serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
            blocks.push(json!({
                "type": "tool_use",
                "id": call.id,
                "name": call.name,
                "input": input,
            }));
        }
        return json!({ "role": "assistant", "content": blocks });
    }
    let mut blocks = Vec::new();
    for img in &msg.images {
        blocks.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": img.mime_type,
                "data": img.data_base64,
            }
        }));
    }
    if !msg.content.is_empty() || blocks.is_empty() {
        blocks.push(json!({ "type": "text", "text": msg.content }));
    }
    json!({
        "role": msg.role,
        "content": blocks,
    })
}

fn first_user_message_text(messages: &[ChatMessage]) -> String {
    messages
        .iter()
        .find(|m| m.role == "user")
        .map(|m| m.content.clone())
        .unwrap_or_default()
}

pub fn apply_tool_aliasing(
    payload: &mut Value,
    session_key: Option<&str>,
    store: &ToolAliasStore,
) -> HashMap<String, String> {
    let mut reverse_map = session_key
        .and_then(|k| store.load(k))
        .unwrap_or_default();
    if let Some(tools) = payload.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools {
            if let Some(name) = tool.get("name").and_then(Value::as_str).map(str::to_owned) {
                let aliased = alias_tool_name(&name);
                if aliased != name {
                    reverse_map.insert(aliased.clone(), name);
                    if let Some(obj) = tool.as_object_mut() {
                        obj.insert("name".to_owned(), Value::String(aliased));
                    }
                }
            }
        }
    }
    if let Some(choice) = payload.get_mut("tool_choice").and_then(Value::as_object_mut)
        && let Some(name) = choice.get("name").and_then(Value::as_str).map(str::to_owned)
    {
        let aliased = alias_tool_name(&name);
        if aliased != name {
            reverse_map.insert(aliased.clone(), name);
            choice.insert("name".to_owned(), Value::String(aliased));
        }
    }
    alias_message_tool_blocks(payload, &mut reverse_map);
    if let Some(key) = session_key
        && !reverse_map.is_empty()
    {
        store.save(key.to_owned(), reverse_map.clone());
    }
    reverse_map
}

fn alias_message_tool_blocks(payload: &mut Value, reverse_map: &mut HashMap<String, String>) {
    let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for msg in messages {
        let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for block in blocks {
            let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
            let field = match block_type {
                "tool_use" => "name",
                "tool_reference" => "tool_name",
                _ => continue,
            };
            if let Some(name) = block.get(field).and_then(Value::as_str).map(str::to_owned) {
                let aliased = alias_tool_name(&name);
                if aliased != name {
                    reverse_map.insert(aliased.clone(), name);
                    if let Some(obj) = block.as_object_mut() {
                        obj.insert(field.to_owned(), Value::String(aliased));
                    }
                }
            }
        }
    }
}

pub fn alias_tool_name(name: &str) -> String {
    if name.is_empty() || name.starts_with("mcp__") {
        return name.to_owned();
    }
    format!("{CLAUDE_MCP_ALIAS_PREFIX}{name}")
}

pub fn unalias_tool_name(name: &str, reverse_map: &HashMap<String, String>) -> String {
    if let Some(original) = reverse_map.get(name) {
        return original.clone();
    }
    let prefixed = format!("{CLAUDE_MCP_ALIAS_PREFIX}{name}");
    if let Some(original) = reverse_map.get(&prefixed) {
        return original.clone();
    }
    if let Some(stripped) = name.strip_prefix(CLAUDE_MCP_ALIAS_PREFIX) {
        return stripped.to_owned();
    }
    let suffix = format!("__{name}");
    if let Some((_, original)) = reverse_map.iter().find(|(k, _)| k.ends_with(&suffix)) {
        return original.clone();
    }
    name.to_owned()
}

pub fn unalias_sse_line(line: &str, reverse_map: &HashMap<String, String>) -> String {
    let trimmed = line.trim();
    let Some(raw) = trimmed.strip_prefix("data:") else {
        return line.to_owned();
    };
    let json_str = raw.trim();
    let Ok(mut val) = serde_json::from_str::<Value>(json_str) else {
        return line.to_owned();
    };
    let Some(block) = val.get_mut("content_block").and_then(Value::as_object_mut) else {
        return line.to_owned();
    };
    let field = match block.get("type").and_then(Value::as_str) {
        Some("tool_use") => "name",
        Some("tool_reference") => "tool_name",
        _ => return line.to_owned(),
    };
    if let Some(name) = block.get(field).and_then(Value::as_str).map(str::to_owned) {
        let restored = unalias_tool_name(&name, reverse_map);
        if restored != name {
            block.insert(field.to_owned(), Value::String(restored));
            if let Ok(serialized) = serde_json::to_string(&val) {
                return format!("data: {serialized}");
            }
        }
    }
    line.to_owned()
}

pub fn apply_cache_control_rules(payload: &mut Value, use_1h_ttl: bool) {
    ensure_tools_cache_control(payload);
    ensure_system_cache_control(payload);
    ensure_messages_cache_control(payload);
    enforce_cache_control_limit(payload, 4);
    if use_1h_ttl {
        upgrade_cache_control_ttl(payload, "1h");
    }
    normalize_cache_control_ttl_order(payload);
}

fn ensure_tools_cache_control(payload: &mut Value) {
    let Some(tools) = payload.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    if tools.iter().any(|t| t.get("cache_control").is_some()) {
        return;
    }
    if let Some(last) = tools
        .iter_mut()
        .rev()
        .find(|t| !t.get("defer_loading").and_then(Value::as_bool).unwrap_or(false))
        && let Some(obj) = last.as_object_mut()
    {
        obj.insert("cache_control".to_owned(), json!({ "type": "ephemeral" }));
    }
}

fn ensure_system_cache_control(payload: &mut Value) {
    let Some(system) = payload.get_mut("system").and_then(Value::as_array_mut) else {
        return;
    };
    if system.iter().any(|b| b.get("cache_control").is_some()) {
        return;
    }
    let target = system.iter_mut().rev().find(|b| {
        b.get("text")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.trim().is_empty() && !t.starts_with("x-anthropic-billing-header:"))
    });
    if let Some(block) = target
        && let Some(obj) = block.as_object_mut()
    {
        obj.insert("cache_control".to_owned(), json!({ "type": "ephemeral" }));
    }
}

fn ensure_messages_cache_control(payload: &mut Value) {
    let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let already_marked = messages.iter().any(|m| {
        m.get("content")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|b| b.get("cache_control").is_some()))
    });
    if already_marked {
        return;
    }
    for msg in messages.iter_mut().rev() {
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if let Some(arr) = msg.get_mut("content").and_then(Value::as_array_mut)
            && let Some(last) = arr.last_mut()
            && let Some(obj) = last.as_object_mut()
        {
            obj.insert("cache_control".to_owned(), json!({ "type": "ephemeral" }));
            return;
        }
    }
}

fn enforce_cache_control_limit(payload: &mut Value, max_blocks: usize) {
    let mut locations: Vec<(u8, usize, usize)> = Vec::new();
    collect_cache_control_locations(payload, &mut locations);
    if locations.len() <= max_blocks {
        return;
    }
    let to_drop = locations.len() - max_blocks;
    for &(section, idx, sub_idx) in locations.iter().take(to_drop) {
        remove_cache_control_at(payload, section, idx, sub_idx);
    }
}

fn collect_cache_control_locations(payload: &Value, out: &mut Vec<(u8, usize, usize)>) {
    if let Some(tools) = payload.get("tools").and_then(Value::as_array) {
        for (i, t) in tools.iter().enumerate() {
            if t.get("cache_control").is_some() {
                out.push((0, i, 0));
            }
        }
    }
    if let Some(system) = payload.get("system").and_then(Value::as_array) {
        for (i, b) in system.iter().enumerate() {
            if b.get("cache_control").is_some() {
                out.push((1, i, 0));
            }
        }
    }
    if let Some(messages) = payload.get("messages").and_then(Value::as_array) {
        for (i, m) in messages.iter().enumerate() {
            if let Some(arr) = m.get("content").and_then(Value::as_array) {
                for (j, b) in arr.iter().enumerate() {
                    if b.get("cache_control").is_some() {
                        out.push((2, i, j));
                    }
                }
            }
        }
    }
}

fn remove_cache_control_at(payload: &mut Value, section: u8, idx: usize, sub_idx: usize) {
    match section {
        0 => {
            if let Some(obj) = payload
                .get_mut("tools")
                .and_then(Value::as_array_mut)
                .and_then(|a| a.get_mut(idx))
                .and_then(Value::as_object_mut)
            {
                obj.remove("cache_control");
            }
        }
        1 => {
            if let Some(obj) = payload
                .get_mut("system")
                .and_then(Value::as_array_mut)
                .and_then(|a| a.get_mut(idx))
                .and_then(Value::as_object_mut)
            {
                obj.remove("cache_control");
            }
        }
        _ => {
            if let Some(obj) = payload
                .get_mut("messages")
                .and_then(Value::as_array_mut)
                .and_then(|a| a.get_mut(idx))
                .and_then(|m| m.get_mut("content"))
                .and_then(Value::as_array_mut)
                .and_then(|a| a.get_mut(sub_idx))
                .and_then(Value::as_object_mut)
            {
                obj.remove("cache_control");
            }
        }
    }
}

fn upgrade_cache_control_ttl(payload: &mut Value, ttl: &str) {
    visit_cache_controls_mut(payload, &mut |cc| {
        if cc.get("ttl").is_none() {
            cc.insert("ttl".to_owned(), Value::String(ttl.to_owned()));
        }
    });
}

fn normalize_cache_control_ttl_order(payload: &mut Value) {
    let mut saw_short_ttl = false;
    visit_cache_controls_mut(payload, &mut |cc| {
        let is_1h = cc.get("ttl").and_then(Value::as_str) == Some("1h");
        if is_1h && saw_short_ttl {
            cc.remove("ttl");
        } else if !is_1h {
            saw_short_ttl = true;
        }
    });
}

fn visit_cache_controls_mut(payload: &mut Value, f: &mut impl FnMut(&mut Map<String, Value>)) {
    if let Some(tools) = payload.get_mut("tools").and_then(Value::as_array_mut) {
        for t in tools {
            if let Some(cc) = t.get_mut("cache_control").and_then(Value::as_object_mut) {
                f(cc);
            }
        }
    }
    if let Some(system) = payload.get_mut("system").and_then(Value::as_array_mut) {
        for b in system {
            if let Some(cc) = b.get_mut("cache_control").and_then(Value::as_object_mut) {
                f(cc);
            }
        }
    }
    if let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) {
        for m in messages {
            if let Some(arr) = m.get_mut("content").and_then(Value::as_array_mut) {
                for b in arr {
                    if let Some(cc) = b.get_mut("cache_control").and_then(Value::as_object_mut) {
                        f(cc);
                    }
                }
            }
        }
    }
}

pub fn sign_anthropic_messages_body(body: &[u8]) -> Result<Vec<u8>, VendorError> {
    let Some(cch_offset) = find_cch_digits_offset(body) else {
        return Ok(body.to_vec());
    };
    let mut unsigned = body.to_vec();
    unsigned[cch_offset..cch_offset + 5].copy_from_slice(b"00000");
    let normalized = normalize_cch_input(&unsigned)?;
    let hash = xxh64(&normalized, CLAUDE_CCH_SEED) & 0xF_FFFF;
    let cch = format!("{hash:05x}");
    unsigned[cch_offset..cch_offset + 5].copy_from_slice(cch.as_bytes());
    Ok(unsigned)
}

fn find_cch_digits_offset(body: &[u8]) -> Option<usize> {
    let needle = b"x-anthropic-billing-header:";
    let billing_pos = body.windows(needle.len()).position(|w| w == needle)?;
    let tail = &body[billing_pos..];
    let cch_tag = b"cch=";
    let mut search = 0;
    while search + cch_tag.len() + 6 <= tail.len() {
        let rel = tail[search..]
            .windows(cch_tag.len())
            .position(|w| w == cch_tag)?;
        let digits = search + rel + cch_tag.len();
        let end = digits + 5;
        if tail.get(end) == Some(&b';')
            && tail[digits..end]
                .iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        {
            return Some(billing_pos + digits);
        }
        search = digits;
    }
    None
}

fn normalize_cch_input(body: &[u8]) -> Result<Vec<u8>, VendorError> {
    let mut scanner = CchScanner {
        body,
        pos: 0,
        edits: Vec::new(),
    };
    scanner.parse_value(true)?;
    scanner.skip_ws();
    if scanner.pos != body.len() {
        return Err(VendorError::Other("trailing bytes in CCH JSON".to_owned()));
    }
    scanner.edits.sort_by_key(|&(start, _)| start);
    let mut out = Vec::with_capacity(body.len());
    let mut last = 0;
    for (start, end) in scanner.edits {
        if start < last || end > body.len() {
            return Err(VendorError::Other("overlapping CCH edit".to_owned()));
        }
        out.extend_from_slice(&body[last..start]);
        last = end;
    }
    out.extend_from_slice(&body[last..]);
    Ok(out)
}

struct CchMember {
    start: usize,
    end: usize,
    comma_before: Option<usize>,
    comma_after: Option<usize>,
    excluded: bool,
}

struct CchScanner<'a> {
    body: &'a [u8],
    pos: usize,
    edits: Vec<(usize, usize)>,
}

impl CchScanner<'_> {
    fn skip_ws(&mut self) {
        while self
            .body
            .get(self.pos)
            .is_some_and(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        {
            self.pos += 1;
        }
    }

    fn consume(&mut self, expected: u8) -> bool {
        if self.body.get(self.pos) == Some(&expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn parse_value(&mut self, collect: bool) -> Result<(), VendorError> {
        self.skip_ws();
        match self.body.get(self.pos).copied() {
            Some(b'{') => self.parse_object(collect),
            Some(b'[') => self.parse_array(collect),
            Some(b'"') => self.parse_string().map(|_| ()),
            Some(_) => self.parse_primitive(),
            None => Err(VendorError::Other("unexpected EOF in CCH JSON".to_owned())),
        }
    }

    fn parse_primitive(&mut self) -> Result<(), VendorError> {
        let start = self.pos;
        while let Some(&b) = self.body.get(self.pos) {
            if matches!(b, b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n') {
                break;
            }
            self.pos += 1;
        }
        if self.pos == start {
            return Err(VendorError::Other("empty primitive in CCH JSON".to_owned()));
        }
        Ok(())
    }

    fn parse_string(&mut self) -> Result<(usize, usize), VendorError> {
        if self.body.get(self.pos) != Some(&b'"') {
            return Err(VendorError::Other("expected JSON string".to_owned()));
        }
        let start = self.pos;
        self.pos += 1;
        while let Some(&b) = self.body.get(self.pos) {
            if b == b'\\' {
                self.pos = self.pos.saturating_add(2);
            } else if b == b'"' {
                self.pos += 1;
                return Ok((start, self.pos));
            } else {
                self.pos += 1;
            }
        }
        Err(VendorError::Other("unterminated JSON string".to_owned()))
    }

    fn parse_array(&mut self, collect: bool) -> Result<(), VendorError> {
        self.pos += 1;
        self.skip_ws();
        if self.consume(b']') {
            return Ok(());
        }
        loop {
            self.parse_value(collect)?;
            self.skip_ws();
            if self.consume(b',') {
                continue;
            }
            if self.consume(b']') {
                return Ok(());
            }
            return Err(VendorError::Other("expected ']' in CCH JSON".to_owned()));
        }
    }

    fn parse_object(&mut self, collect: bool) -> Result<(), VendorError> {
        self.pos += 1;
        self.skip_ws();
        if self.consume(b'}') {
            return Ok(());
        }
        let mut members = Vec::new();
        let mut comma_before = None;
        loop {
            self.skip_ws();
            let member_start = self.pos;
            let (key_start, key_end) = self.parse_string()?;
            self.skip_ws();
            if !self.consume(b':') {
                return Err(VendorError::Other("expected ':' in CCH JSON".to_owned()));
            }
            self.skip_ws();
            let key = &self.body[key_start..key_end];
            let excluded = collect && is_cch_excluded_key(key);
            if collect && key == b"\"model\"" && self.body.get(self.pos) == Some(&b'"') {
                let (vs, ve) = self.parse_string()?;
                if vs + 1 < ve - 1 {
                    self.edits.push((vs + 1, ve - 1));
                }
            } else {
                self.parse_value(collect && !excluded)?;
            }
            let member_end = self.pos;
            self.skip_ws();
            let comma_after = if self.consume(b',') {
                Some(self.pos - 1)
            } else {
                None
            };
            members.push(CchMember {
                start: member_start,
                end: member_end,
                comma_before,
                comma_after,
                excluded,
            });
            if comma_after.is_some() {
                comma_before = comma_after;
                continue;
            }
            if self.consume(b'}') {
                break;
            }
            return Err(VendorError::Other("expected '}' in CCH JSON".to_owned()));
        }
        if collect {
            self.add_excluded_edits(&members);
        }
        Ok(())
    }

    fn add_excluded_edits(&mut self, members: &[CchMember]) {
        let mut start = 0;
        while start < members.len() {
            if !members[start].excluded {
                start += 1;
                continue;
            }
            let mut end = start;
            while end + 1 < members.len() && members[end + 1].excluded {
                end += 1;
            }
            if end + 1 < members.len() {
                if let Some(ca) = members[end].comma_after {
                    self.edits.push((members[start].start, ca + 1));
                }
            } else if let Some(cb) = members[start].comma_before {
                self.edits.push((cb, members[end].end));
            } else {
                self.edits.push((members[start].start, members[end].end));
            }
            start = end + 1;
        }
    }
}

fn is_cch_excluded_key(key: &[u8]) -> bool {
    matches!(
        key,
        b"\"max_tokens\"" | b"\"fallbacks\"" | b"\"fallback_credit_token\""
    )
}

pub fn xxh64(data: &[u8], seed: u64) -> u64 {
    const P1: u64 = 0x9E37_79B1_85EB_CA87;
    const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
    const P3: u64 = 0x1656_67B1_9E37_79F9;
    const P4: u64 = 0x85EB_CA77_C2B2_AE63;
    const P5: u64 = 0x27D4_EB2F_1656_67C5;

    let mut pos = 0;
    let mut hash = if data.len() >= 32 {
        let mut v1 = seed.wrapping_add(P1).wrapping_add(P2);
        let mut v2 = seed.wrapping_add(P2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(P1);
        while pos + 32 <= data.len() {
            v1 = xxh64_round(v1, read_le_u64(&data[pos..pos + 8]));
            v2 = xxh64_round(v2, read_le_u64(&data[pos + 8..pos + 16]));
            v3 = xxh64_round(v3, read_le_u64(&data[pos + 16..pos + 24]));
            v4 = xxh64_round(v4, read_le_u64(&data[pos + 24..pos + 32]));
            pos += 32;
        }
        let mut h = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
        h = xxh64_merge_round(h, v1);
        h = xxh64_merge_round(h, v2);
        h = xxh64_merge_round(h, v3);
        xxh64_merge_round(h, v4)
    } else {
        seed.wrapping_add(P5)
    };
    hash = hash.wrapping_add(data.len() as u64);
    while pos + 8 <= data.len() {
        let k1 = xxh64_round(0, read_le_u64(&data[pos..pos + 8]));
        hash ^= k1;
        hash = hash.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
        pos += 8;
    }
    if pos + 4 <= data.len() {
        hash ^= u64::from(read_le_u32(&data[pos..pos + 4])).wrapping_mul(P1);
        hash = hash.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        pos += 4;
    }
    while pos < data.len() {
        hash ^= u64::from(data[pos]).wrapping_mul(P5);
        hash = hash.rotate_left(11).wrapping_mul(P1);
        pos += 1;
    }
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(P2);
    hash ^= hash >> 29;
    hash = hash.wrapping_mul(P3);
    hash ^ (hash >> 32)
}

fn xxh64_round(acc: u64, input: u64) -> u64 {
    const P1: u64 = 0x9E37_79B1_85EB_CA87;
    const P2: u64 = 0xC2B2_AE3D_27D4_EB4F;
    acc.wrapping_add(input.wrapping_mul(P2))
        .rotate_left(31)
        .wrapping_mul(P1)
}

fn xxh64_merge_round(acc: u64, val: u64) -> u64 {
    const P1: u64 = 0x9E37_79B1_85EB_CA87;
    const P4: u64 = 0x85EB_CA77_C2B2_AE63;
    let v = xxh64_round(0, val);
    (acc ^ v).wrapping_mul(P1).wrapping_add(P4)
}

fn read_le_u64(slice: &[u8]) -> u64 {
    let mut buf = [0_u8; 8];
    buf.copy_from_slice(slice);
    u64::from_le_bytes(buf)
}

fn read_le_u32(slice: &[u8]) -> u32 {
    let mut buf = [0_u8; 4];
    buf.copy_from_slice(slice);
    u32::from_le_bytes(buf)
}

pub fn parse_claude_json_response(
    body: &[u8],
    reverse_map: &HashMap<String, String>,
) -> Result<CompleteRes, VendorError> {
    let root: Value = serde_json::from_slice(body)
        .map_err(|e| VendorError::Other(format!("invalid claude response json: {e}")))?;
    let mut text = String::new();
    let mut tool_calls = Vec::new();
    if let Some(blocks) = root.get("content").and_then(Value::as_array) {
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        text.push_str(t);
                    }
                }
                Some("tool_use") => {
                    let id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let raw_name = block.get("name").and_then(Value::as_str).unwrap_or_default();
                    let name = unalias_tool_name(raw_name, reverse_map);
                    let arguments = block
                        .get("input")
                        .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "{}".to_owned()))
                        .unwrap_or_else(|| "{}".to_owned());
                    tool_calls.push(ToolCall {
                        id,
                        name,
                        arguments,
                    });
                }
                _ => {}
            }
        }
    }
    let finish_reason = root
        .get("stop_reason")
        .and_then(Value::as_str)
        .unwrap_or("end_turn")
        .to_owned();
    let usage = parse_token_usage(root.get("usage"));
    Ok(CompleteRes {
        content: text,
        tool_calls,
        finish_reason,
        usage,
    })
}

struct SseAccumulator {
    text: String,
    tool_calls: HashMap<usize, (String, String, String)>,
    finish_reason: String,
    prompt_tokens: u32,
    completion_tokens: u32,
    stage: u8,
}

pub fn parse_claude_sse_response(
    body: &[u8],
    reverse_map: &HashMap<String, String>,
) -> Result<CompleteRes, VendorError> {
    let raw = std::str::from_utf8(body).map_err(|_| truncated_502("non-utf8 stream body"))?;
    let mut acc = SseAccumulator {
        text: String::new(),
        tool_calls: HashMap::new(),
        finish_reason: "end_turn".to_owned(),
        prompt_tokens: 0,
        completion_tokens: 0,
        stage: 0,
    };
    for line in raw.lines() {
        let unaliased = unalias_sse_line(line, reverse_map);
        let Some(data) = unaliased.trim().strip_prefix("data:") else {
            continue;
        };
        let payload = data.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let event: Value = serde_json::from_str(payload)
            .map_err(|_| truncated_502("malformed claude stream json"))?;
        apply_sse_event(&mut acc, &event, reverse_map)?;
    }
    if acc.stage != 7 {
        return Err(truncated_502(
            "upstream stream closed before message_stop",
        ));
    }
    let mut indexed: Vec<(usize, (String, String, String))> = acc.tool_calls.into_iter().collect();
    indexed.sort_by_key(|(idx, _)| *idx);
    let tool_calls = indexed
        .into_iter()
        .map(|(_, (id, name, arguments))| ToolCall {
            id,
            name,
            arguments: if arguments.is_empty() {
                "{}".to_owned()
            } else {
                arguments
            },
        })
        .collect();
    Ok(CompleteRes {
        content: acc.text,
        tool_calls,
        finish_reason: acc.finish_reason,
        usage: Some(TokenUsage {
            prompt_tokens: acc.prompt_tokens,
            completion_tokens: acc.completion_tokens,
            ..TokenUsage::default()
        }),
    })
}

fn apply_sse_event(
    acc: &mut SseAccumulator,
    event: &Value,
    reverse_map: &HashMap<String, String>,
) -> Result<(), VendorError> {
    match event.get("type").and_then(Value::as_str) {
        Some("error") => {
            let msg = event
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("upstream stream error");
            return Err(truncated_502(msg));
        }
        Some("message_start") => {
            let id = event.pointer("/message/id").and_then(Value::as_str).unwrap_or("");
            let model = event.pointer("/message/model").and_then(Value::as_str).unwrap_or("");
            if id.trim().is_empty() || model.trim().is_empty() {
                return Err(truncated_502("message_start missing id or model"));
            }
            if let Some(u) = parse_token_usage(event.pointer("/message/usage")) {
                acc.prompt_tokens = u.prompt_tokens;
            }
            acc.stage |= 1;
        }
        Some("content_block_start") => handle_sse_block_start(acc, event, reverse_map),
        Some("content_block_delta") => handle_sse_block_delta(acc, event),
        Some("message_delta") => {
            if let Some(reason) = event.pointer("/delta/stop_reason").and_then(Value::as_str) {
                acc.finish_reason = reason.to_owned();
            }
            if let Some(out) = event.pointer("/usage/output_tokens").and_then(Value::as_u64) {
                acc.completion_tokens = u32::try_from(out).unwrap_or(u32::MAX);
            }
            acc.stage |= 2;
        }
        Some("message_stop") => {
            acc.stage |= 4;
        }
        _ => {}
    }
    Ok(())
}

fn handle_sse_block_start(
    acc: &mut SseAccumulator,
    event: &Value,
    reverse_map: &HashMap<String, String>,
) {
    let idx = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
    let Some(block) = event.get("content_block") else {
        return;
    };
    if block.get("type").and_then(Value::as_str) == Some("tool_use") {
        let id = block.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
        let raw_name = block.get("name").and_then(Value::as_str).unwrap_or("");
        let name = unalias_tool_name(raw_name, reverse_map);
        acc.tool_calls.insert(idx, (id, name, String::new()));
    }
}

fn handle_sse_block_delta(acc: &mut SseAccumulator, event: &Value) {
    let idx = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
    let Some(delta) = event.get("delta") else {
        return;
    };
    match delta.get("type").and_then(Value::as_str) {
        Some("text_delta") => {
            if let Some(t) = delta.get("text").and_then(Value::as_str) {
                acc.text.push_str(t);
            }
        }
        Some("input_json_delta") => {
            if let Some(part) = delta.get("partial_json").and_then(Value::as_str)
                && let Some(entry) = acc.tool_calls.get_mut(&idx)
            {
                entry.2.push_str(part);
            }
        }
        _ => {}
    }
}

fn truncated_502(message: &str) -> VendorError {
    VendorError::HttpStatus {
        status: 502,
        code: "stream_truncated".to_owned(),
        message: message.to_owned(),
        retry_after_secs: None,
    }
}

#[derive(Default)]
struct ParsedUsageSlots {
    five_hour: Option<QuotaWindow>,
    seven_day: Option<QuotaWindow>,
    seven_day_oauth: Option<QuotaWindow>,
    scoped: Vec<QuotaWindow>,
}

pub fn parse_claude_usage_response(
    body: &[u8],
    observed_at: i64,
) -> Result<QuotaReading, VendorError> {
    let root: Value = serde_json::from_slice(body)
        .map_err(|e| VendorError::Other(format!("invalid claude usage json: {e}")))?;
    let mut slots = ParsedUsageSlots::default();
    if let Some(limits) = root.get("limits").and_then(Value::as_array) {
        apply_limits_array(limits, &mut slots);
    }
    if let Some(win) = parse_raw_usage_window(root.get("five_hour"), CLAUDE_FIVE_HOUR_SECS, None) {
        slots.five_hour = Some(win);
    }
    if let Some(win) =
        parse_raw_usage_window(root.get("seven_day_oauth_apps"), CLAUDE_SEVEN_DAY_SECS, None)
    {
        slots.seven_day_oauth = Some(win);
    }
    if slots.seven_day.is_none()
        && let Some(win) =
            parse_raw_usage_window(root.get("seven_day"), CLAUDE_SEVEN_DAY_SECS, None)
    {
        slots.seven_day = Some(win);
    }
    for (field, model_scope) in [("seven_day_opus", "opus"), ("seven_day_sonnet", "sonnet")] {
        if let Some(win) = parse_raw_usage_window(
            root.get(field),
            CLAUDE_SEVEN_DAY_SECS,
            Some(model_scope.to_owned()),
        ) {
            slots.scoped.push(win);
        }
    }
    let mut windows = Vec::new();
    if let Some(win) = slots.five_hour {
        windows.push(win);
    }
    if let Some(win) = slots.seven_day_oauth.or(slots.seven_day) {
        windows.push(win);
    }
    windows.extend(slots.scoped);
    Ok(QuotaReading {
        observed_at,
        windows,
        balance: BalanceState::Subscription,
    })
}

fn apply_limits_array(limits: &[Value], slots: &mut ParsedUsageSlots) {
    for item in limits {
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
        let used = item
            .get("utilization")
            .or_else(|| item.get("percent"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let reset_at = item
            .get("resets_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_unix);
        match kind {
            "session" => {
                slots.five_hour = Some(QuotaWindow {
                    model: None,
                    window_secs: CLAUDE_FIVE_HOUR_SECS,
                    used_percent: used,
                    reset_at,
                });
            }
            "weekly_all" => {
                slots.seven_day = Some(QuotaWindow {
                    model: None,
                    window_secs: CLAUDE_SEVEN_DAY_SECS,
                    used_percent: used,
                    reset_at,
                });
            }
            "weekly_scoped" => {
                let scope = item.get("scope").and_then(Value::as_str).unwrap_or("");
                if scope.eq_ignore_ascii_case("oauth apps") {
                    slots.seven_day_oauth = Some(QuotaWindow {
                        model: None,
                        window_secs: CLAUDE_SEVEN_DAY_SECS,
                        used_percent: used,
                        reset_at,
                    });
                } else if !scope.is_empty() {
                    slots.scoped.push(QuotaWindow {
                        model: Some(scope.to_owned()),
                        window_secs: CLAUDE_SEVEN_DAY_SECS,
                        used_percent: used,
                        reset_at,
                    });
                }
            }
            _ => {}
        }
    }
}

fn parse_raw_usage_window(
    val: Option<&Value>,
    window_secs: i64,
    model: Option<String>,
) -> Option<QuotaWindow> {
    let obj = val?.as_object()?;
    let used = obj.get("utilization").and_then(Value::as_f64)?;
    let reset_at = obj
        .get("resets_at")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_unix);
    Some(QuotaWindow {
        model,
        window_secs,
        used_percent: used,
        reset_at,
    })
}

fn parse_claude_http_error(model: &str, resp: &HttpResponse) -> VendorError {
    let parsed: Option<Value> = serde_json::from_slice(&resp.body).ok();
    let raw_code = parsed
        .as_ref()
        .and_then(|v| v.pointer("/error/type").and_then(Value::as_str))
        .unwrap_or("upstream_error")
        .to_owned();
    let message = parsed
        .as_ref()
        .and_then(|v| v.pointer("/error/message").and_then(Value::as_str))
        .unwrap_or("upstream request failed")
        .to_owned();
    let lower_msg = message.to_ascii_lowercase();
    let explicit_model_scope = resp
        .header_ci("anthropic-ratelimit-scope")
        .is_some_and(|s| s.eq_ignore_ascii_case("model"));
    let code = if resp.status == 429 && is_fable_model(model) {
        "fable_model_rate_limit".to_owned()
    } else if resp.status == 429 && explicit_model_scope {
        "model_rate_limit".to_owned()
    } else if resp.status == 400 && lower_msg.contains("credit balance is too low") {
        "credit_balance_too_low".to_owned()
    } else {
        raw_code
    };
    VendorError::HttpStatus {
        status: resp.status,
        code,
        message,
        retry_after_secs: resp.retry_after_secs(),
    }
}

fn parse_oauth_token_error(resp: &HttpResponse) -> VendorError {
    let parsed: Option<Value> = serde_json::from_slice(&resp.body).ok();
    let code = parsed
        .as_ref()
        .and_then(|v| v.get("error").and_then(Value::as_str))
        .unwrap_or("")
        .to_ascii_lowercase();
    let desc = parsed
        .as_ref()
        .and_then(|v| v.get("error_description").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    let lower_desc = desc.to_ascii_lowercase();
    if code == "refresh_token_expired"
        || lower_desc.contains("refresh_token_expired")
        || lower_desc.contains("revoked")
    {
        return VendorError::InvalidGrant {
            permanent: true,
            message: if desc.is_empty() { code } else { desc },
        };
    }
    if code == "invalid_grant" {
        return VendorError::InvalidGrant {
            permanent: false,
            message: if desc.is_empty() {
                "invalid_grant".to_owned()
            } else {
                desc
            },
        };
    }
    VendorError::HttpStatus {
        status: resp.status,
        code: if code.is_empty() {
            "oauth_error".to_owned()
        } else {
            code
        },
        message: if desc.is_empty() {
            format!("token endpoint returned status {}", resp.status)
        } else {
            desc
        },
        retry_after_secs: resp.retry_after_secs(),
    }
}

fn parse_token_response(
    body: &[u8],
    fallback_refresh: Option<&SecretString>,
) -> Result<RefreshOutcome, VendorError> {
    let root: Value = serde_json::from_slice(body)
        .map_err(|e| VendorError::Other(format!("invalid token response json: {e}")))?;
    let access = root
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| VendorError::Other("token response missing access_token".to_owned()))?;
    let refresh = root
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(SecretString::new)
        .or_else(|| fallback_refresh.cloned())
        .ok_or_else(|| VendorError::Other("token response missing refresh_token".to_owned()))?;
    let expires_in = root
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3_600);
    Ok(RefreshOutcome {
        grant: TokenGrant {
            access_token: SecretString::new(access),
            refresh_token: refresh,
            expires_at: now_unix_secs().saturating_add(expires_in),
        },
        vendor_meta_json: None,
    })
}

fn parse_profile_response(body: &[u8]) -> Result<ClaudeVendorMeta, VendorError> {
    let root: Value = serde_json::from_slice(body)
        .map_err(|e| VendorError::Other(format!("invalid profile json: {e}")))?;
    Ok(ClaudeVendorMeta {
        account_uuid: root
            .pointer("/account/uuid")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        email: root
            .pointer("/account/email")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        organization_uuid: root
            .pointer("/organization/uuid")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        organization_name: root
            .pointer("/organization/name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        claude_device_ids: Vec::new(),
    })
}

fn merge_profile_into_meta(target: &mut ClaudeVendorMeta, profile: &ClaudeVendorMeta) {
    if !profile.account_uuid.is_empty() {
        target.account_uuid = profile.account_uuid.clone();
    }
    if !profile.email.is_empty() {
        target.email = profile.email.clone();
    }
    if !profile.organization_uuid.is_empty() {
        target.organization_uuid = profile.organization_uuid.clone();
    }
    if !profile.organization_name.is_empty() {
        target.organization_name = profile.organization_name.clone();
    }
}

fn parse_token_usage(val: Option<&Value>) -> Option<TokenUsage> {
    let obj = val?.as_object()?;
    let prompt = obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let completion = obj.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
    Some(TokenUsage {
        prompt_tokens: u32::try_from(prompt).unwrap_or(u32::MAX),
        completion_tokens: u32::try_from(completion).unwrap_or(u32::MAX),
        ..TokenUsage::default()
    })
}

fn http_to_vendor_err(err: HttpClientError) -> VendorError {
    VendorError::Network(err.to_string())
}

pub fn is_valid_device_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn next_entropy() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    nanos ^ ENTROPY_COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn deterministic_hex_64(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    bytes_to_lower_hex(&digest)
}

fn stable_uuid_v4(seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let mut b = [0_u8; 16];
    b.copy_from_slice(&digest[..16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{}-{}-{}-{}-{}",
        bytes_to_lower_hex(&b[0..4]),
        bytes_to_lower_hex(&b[4..6]),
        bytes_to_lower_hex(&b[6..8]),
        bytes_to_lower_hex(&b[8..10]),
        bytes_to_lower_hex(&b[10..16]),
    )
}

fn generate_pkce_verifier() -> Result<String, VendorError> {
    use std::io::Read;

    let mut raw = [0_u8; 96];
    let mut file = std::fs::File::open("/dev/urandom")
        .map_err(|e| VendorError::Other(format!("open /dev/urandom: {e}")))?;
    file.read_exact(&mut raw)
        .map_err(|e| VendorError::Other(format!("read /dev/urandom: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(raw))
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn bytes_to_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn parse_rfc3339_unix(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 20 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let mut total = days * 86_400 + hour * 3_600 + min * 60 + sec;
    let tail = &s[19..];
    let tz_start = tail.find(['Z', 'z', '+', '-'])?;
    let tz = &tail[tz_start..];
    if tz.starts_with('+') || tz.starts_with('-') {
        let sign = if tz.starts_with('+') { 1_i64 } else { -1_i64 };
        let tz_h: i64 = tz.get(1..3)?.parse().ok()?;
        let tz_m: i64 = if tz.as_bytes().get(3) == Some(&b':') {
            tz.get(4..6)?.parse().ok()?
        } else {
            tz.get(3..5)?.parse().ok()?
        };
        total -= sign * (tz_h * 3_600 + tz_m * 60);
    }
    Some(total)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}
