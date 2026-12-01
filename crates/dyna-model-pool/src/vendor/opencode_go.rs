use std::sync::Arc;

use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_kernel::{BoxFuture, KernelError, Payload};
use serde_json::Value;

use crate::context_cell::ContextCell;
use crate::http_client::{
    HttpMethod, HttpRequest, HttpResponse, HttpTransport, OrderedHeaders, RedirectMode,
    USAGE_MAX_BODY_BYTES,
};
use crate::quota::{BalanceState, QuotaReading, QuotaWindow, now_unix_secs};
use crate::store::{AccountRecord, SecretString, Vendor};
use crate::vendor::usage_json::{is_reset_possible, parse_percent, parse_timestamp_secs};
use crate::vendor::{
    ExchangeOAuthReq, ExchangeOAuthRes, RefreshOutcome, StartOAuthReq, StartOAuthRes,
    VendorAdapter, VendorError, http_to_vendor_err,
};

pub const OPENCODE_GO_SERVICE: &str = "service.provider.opencode-go";
pub const OPENCODE_GO_DEFAULT_ROOT: &str = "https://opencode.ai";

const INFERENCE_PATH: &str = "/inference/go";
const USAGE_PATH: &str = "/zen/go/v1/usage";
const USAGE_WINDOWS: [(&str, i64); 3] = [
    ("rolling", 5 * 3_600),
    ("weekly", 7 * 86_400),
    ("monthly", 30 * 86_400),
];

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

    fn usage_url(&self) -> String {
        format!("{}{USAGE_PATH}", self.root)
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

    async fn execute_fetch_usage(
        &self,
        account: &AccountRecord,
    ) -> Result<QuotaReading, VendorError> {
        let resp = self
            .transport
            .send(usage_request(self.usage_url(), &account.grant.access_token))
            .await
            .map_err(http_to_vendor_err)?;
        if resp.status != 200 {
            return Err(usage_status_error(resp));
        }
        parse_opencode_usage(&resp.body, now_unix_secs())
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

    fn fetch_usage<'a>(
        &'a self,
        account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<QuotaReading, VendorError>> {
        Box::pin(async move { self.execute_fetch_usage(account).await })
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
    if matches!(status, 401 | 402 | 429 | 500..=599) {
        VendorError::HttpStatus {
            status,
            code,
            message,
            retry_after_secs: None,
        }
    } else {
        VendorError::Network(message)
    }
}

fn usage_request(url: String, key: &SecretString) -> HttpRequest {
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

fn usage_status_error(resp: HttpResponse) -> VendorError {
    VendorError::HttpStatus {
        status: resp.status,
        code: "usage_error".to_owned(),
        message: format!("usage endpoint returned status {}", resp.status),
        retry_after_secs: resp.retry_after_secs(),
    }
}

pub fn parse_opencode_usage(body: &[u8], now_secs: i64) -> Result<QuotaReading, VendorError> {
    let root: Value = serde_json::from_slice(body)
        .map_err(|e| VendorError::Other(format!("usage response: {e}")))?;
    let windows = USAGE_WINDOWS
        .iter()
        .filter_map(|(key, window_secs)| usage_window(&root, key, *window_secs, now_secs))
        .collect();
    Ok(QuotaReading {
        observed_at: now_secs,
        windows,
        balance: BalanceState::Subscription,
    })
}

fn usage_window(root: &Value, key: &str, window_secs: i64, now_secs: i64) -> Option<QuotaWindow> {
    let meter = root.get("usage")?.get(key)?;
    let rate_limited = meter.get("status").and_then(Value::as_str) == Some("rate-limited");
    let used_percent = if rate_limited {
        100.0
    } else {
        parse_percent(meter.get("percent"))?
    };
    let reset_at = parse_timestamp_secs(meter.get("resetsAt"))
        .filter(|_| used_percent > 0.0)
        .filter(|reset| is_reset_possible(*reset, window_secs, now_secs));
    Some(QuotaWindow {
        model: None,
        window_secs,
        used_percent,
        reset_at,
    })
}
