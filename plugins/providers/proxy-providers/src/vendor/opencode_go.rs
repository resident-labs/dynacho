use std::sync::Arc;

use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_kernel::{BoxFuture, KernelError, Payload};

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

pub const OPENCODE_GO_SERVICE: &str = "service.provider.opencode-go";
pub const OPENCODE_GO_DEFAULT_ROOT: &str = "https://opencode.ai";

const INFERENCE_PATH: &str = "/inference/go";
const VERIFY_PATH: &str = "/zen/go/v1/usage";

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

    fn inference_base(&self) -> String {
        format!("{}{INFERENCE_PATH}", self.root)
    }

    fn verify_url(&self) -> String {
        format!("{}{VERIFY_PATH}", self.root)
    }

    async fn execute_complete(
        &self,
        account: &AccountRecord,
        mut req: CompleteReq,
    ) -> Result<CompleteRes, VendorError> {
        let Some(ctx) = self.ctx.get() else {
            return Err(VendorError::Other(
                "the OpenCode Go plugin is not mounted".to_owned(),
            ));
        };
        req.config.api_key = Some(account.grant.access_token.expose().to_owned());
        req.config.base_url = Some(self.inference_base());
        let input = Payload::json(&req).map_err(service_to_vendor_err)?;
        let out = ctx
            .call_service(OPENCODE_GO_SERVICE, "complete", input)
            .await
            .map_err(service_to_vendor_err)?;
        out.parse_json()
            .map_err(|e| VendorError::Other(format!("unreadable completion: {e}")))
    }

    async fn execute_verify_key(&self, key: &SecretString) -> Result<(), VendorError> {
        let resp = self
            .transport
            .send(verify_request(self.verify_url(), key))
            .await
            .map_err(http_to_vendor_err)?;
        if resp.status != 200 {
            return Err(verify_status_error(resp));
        }
        Ok(())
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

    fn verify_key<'a>(
        &'a self,
        key: &'a SecretString,
    ) -> BoxFuture<'a, Result<(), VendorError>> {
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

pub fn service_to_vendor_err(err: KernelError) -> VendorError {
    let KernelError::Plugin { code, message } = err else {
        return VendorError::Network(err.to_string());
    };
    let Some(status) = code.strip_prefix("http_").and_then(|raw| raw.parse().ok()) else {
        return VendorError::Network(message);
    };
    VendorError::HttpStatus {
        status,
        code,
        message,
        retry_after_secs: None,
    }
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
