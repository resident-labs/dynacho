use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use dyna_accounts_contracts::ModelOption;

use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_kernel::BoxFuture;

use crate::context_cell::ContextCell;
use crate::http_client::{
    HttpMethod, HttpRequest, HttpResponse, HttpTransport, OrderedHeaders, RedirectMode,
    USAGE_MAX_BODY_BYTES,
};
use crate::store::{AccountRecord, SecretString, Vendor};
use crate::vendor::{
    ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq, StartOAuthRes,
    VendorAdapter, VendorError, http_to_vendor_err,
};

use crate::vendor::models::derive_model_label;
use crate::vendor::opencode_go_transport::{CodecTransport, codec_to_vendor_err};

pub const OPENCODE_GO_DEFAULT_ROOT: &str = "https://opencode.ai";

const SESSION_HEADER: &str = "x-opencode-session";
const VERIFY_PATH: &str = "/zen/go/v1/usage";
const VERIFY_TIMEOUT: Duration = Duration::from_secs(5);

pub struct OpenCodeGoAdapter {
    transport: Arc<dyn HttpTransport>,
    ctx: ContextCell,
    root: String,
}

impl OpenCodeGoAdapter {
    pub fn new(transport: Arc<dyn HttpTransport>, root: impl Into<String>) -> Self {
        Self {
            transport,
            ctx: ContextCell::new(),
            root: root.into().trim_end_matches('/').to_owned(),
        }
    }

    pub fn with_context(mut self, ctx: ContextCell) -> Self {
        self.ctx = ctx;
        self
    }

    fn verify_url(&self) -> String {
        format!("{}{VERIFY_PATH}", self.root)
    }

    async fn execute_complete(
        &self,
        account: &AccountRecord,
        mut req: CompleteReq,
    ) -> Result<CompleteRes, VendorError> {
        let protocol = match req.config.model.trim().to_ascii_lowercase().as_str() {
            model
                if model.starts_with("claude-")
                    || model.starts_with("qwen")
                    || matches!(model, "minimax-m2.7" | "minimax-m3") =>
            {
                Protocol::Anthropic
            }
            model if model.starts_with("gemini-") => {
                if !valid_model_segment(req.config.model.trim()) {
                    return Err(VendorError::Other(
                        "invalid OpenCode Go Gemini model ID".to_owned(),
                    ));
                }
                Protocol::Gemini
            }
            _ => Protocol::OpenAi,
        };
        req.config.api_key = Some(account.grant.access_token.expose().to_owned());
        req.config.base_url = Some(format!("{}/inference/go{}", self.root, protocol.path()));
        let session = req
            .stream_session_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let header = session.map_or_else(
            || {
                let mut hash = DefaultHasher::new();
                req.config.api_key.hash(&mut hash);
                format!("nacho-{:016x}", hash.finish())
            },
            str::to_owned,
        );
        req.headers.clear();
        req.headers.insert(SESSION_HEADER.to_owned(), header);

        let transport = CodecTransport::new(self.transport.clone(), self.ctx.clone());
        let result = match protocol {
            Protocol::Anthropic => llm::anthropic::complete(&transport, &req).await,
            Protocol::Gemini => llm::gemini::complete(&transport, &req).await,
            Protocol::OpenAi => llm::openai::complete(&transport, &req).await,
        };
        if let Some(content) = transport.into_cancelled() {
            return Ok(CompleteRes {
                content,
                tool_calls: Vec::new(),
                finish_reason: "stop".to_owned(),
                usage: None,
            });
        }
        result.map_err(codec_to_vendor_err)
    }

    async fn execute_verify_key(&self, key: &SecretString) -> Result<(), VendorError> {
        tokio::time::timeout(VERIFY_TIMEOUT, async {
            let resp = self
                .transport
                .send_stream(verify_request(self.verify_url(), key))
                .await
                .map_err(http_to_vendor_err)?;
            if resp.status != 200 {
                return Err(verify_status_error(HttpResponse {
                    status: resp.status,
                    headers: resp.headers,
                    body: Vec::new(),
                }));
            }
            resp.collect().await.map_err(http_to_vendor_err)?;
            Ok(())
        })
        .await
        .map_err(|_| VendorError::Network("OpenCode Go key check timed out".to_owned()))?
    }
}

impl VendorAdapter for OpenCodeGoAdapter {
    fn vendor_id(&self) -> Vendor {
        Vendor::OpenCodeGo
    }

    fn complete<'a>(
        &'a self,
        account: &'a AccountRecord,
        req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        Box::pin(async move { self.execute_complete(account, req).await })
    }

    fn static_models(&self) -> Vec<ModelOption> {
        [
            "qwen4-max",
            "qwen3.8-max",
            "qwen3.8-flash",
            "qwen3.7-plus",
            "glm-5.3",
            "glm-5.3-flash",
            "glm-5.2",
            "kimi-k3.1-pro",
            "kimi-k3",
            "kimi-k2.7-code",
            "deepseek-v4-pro",
            "deepseek-v4.1-flash",
            "minimax-m3",
            "minimax-m3.1-flash",
            "minimax-m2.7",
            "gpt-6-luna",
            "gpt-5.6-luna",
            "claude-haiku-5-5",
            "gemini-4-argon",
            "grok-4.7",
            "mimo-v2.6-pro",
            "mimo-v2.6-flash",
            "mimo-v2.5-pro",
            "step-5-preview",
            "longcat-2.5",
        ]
        .into_iter()
        .map(|id| ModelOption {
            id: id.to_owned(),
            label: derive_model_label(id),
        })
        .collect()
    }

    fn refresh<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>> {
        Box::pin(async {
            Err(VendorError::InvalidGrant {
                permanent: true,
                message: "OpenCode Go refused this key".to_owned(),
            })
        })
    }

    fn verify_key<'a>(&'a self, key: &'a SecretString) -> BoxFuture<'a, Result<(), VendorError>> {
        Box::pin(async move { self.execute_verify_key(key).await })
    }

    fn start_oauth<'a>(
        &'a self,
        _req: StartOAuthReq,
    ) -> BoxFuture<'a, Result<StartOAuthRes, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("start_oauth")) })
    }

    fn exchange_oauth<'a>(
        &'a self,
        _req: ExchangeOAuthReq,
    ) -> BoxFuture<'a, Result<ExchangeOAuthRes, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("exchange_oauth")) })
    }
}

enum Protocol {
    Anthropic,
    Gemini,
    OpenAi,
}

impl Protocol {
    fn path(&self) -> &'static str {
        match self {
            Self::Anthropic => "/anthropic/v1",
            Self::Gemini => "/google/v1beta",
            Self::OpenAi => "/openai/v1",
        }
    }
}

fn valid_model_segment(model: &str) -> bool {
    !model.is_empty()
        && !matches!(model, "." | "..")
        && model
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn verify_request(url: String, key: &SecretString) -> HttpRequest {
    let mut headers = OrderedHeaders::new();
    headers.push("Authorization", format!("Bearer {}", key.expose()));
    headers.push("Accept", "application/json");
    HttpRequest {
        method: HttpMethod::Get,
        url,
        headers,
        body: Vec::new(),
        redirect: RedirectMode::None,
        max_body_bytes: USAGE_MAX_BODY_BYTES,
    }
}

fn verify_status_error(resp: HttpResponse) -> VendorError {
    VendorError::HttpStatus {
        status: resp.status,
        code: "key_verify_error".to_owned(),
        message: format!("key check returned status {}", resp.status),
        retry_after_secs: resp.retry_after_secs(),
    }
}
