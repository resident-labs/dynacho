pub mod codex;
mod codex_error;
mod codex_oauth;
mod codex_request;
mod codex_stream;
pub mod models;
pub mod opencode_go;
mod opencode_go_transport;

#[cfg(test)]
mod codex_stream_tests;
#[cfg(test)]
mod models_tests;
#[cfg(test)]
mod opencode_go_stream_tests;
#[cfg(test)]
mod opencode_go_tests;
#[cfg(test)]
mod opencode_go_wire_tests;

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use nacho_contracts::llm::{CompleteReq, CompleteRes};
use nacho_kernel::BoxFuture;
use thiserror::Error;

use dyna_accounts_contracts::ModelOption;
use crate::http_client::HttpClientError;
use crate::store::{AccountRecord, SecretString, TokenGrant, Vendor};

#[derive(Clone)]
pub struct RefreshOutcome {
    pub grant: TokenGrant,
    pub vendor_meta_json: Option<String>,
}

impl fmt::Debug for RefreshOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RefreshOutcome")
            .field("grant", &self.grant)
            .field("has_vendor_meta", &self.vendor_meta_json.is_some())
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct StartOAuthReq {
    pub redirect_uri: String,
    pub state: String,
}

#[derive(Clone)]
pub struct StartOAuthRes {
    pub auth_url: String,
    pub pkce_verifier: SecretString,
    pub state: String,
}

impl fmt::Debug for StartOAuthRes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StartOAuthRes")
            .field("auth_url", &self.auth_url)
            .field("pkce_verifier", &"[REDACTED]")
            .field("state", &self.state)
            .finish()
    }
}

#[derive(Clone)]
pub struct ExchangeOAuthReq {
    pub code: SecretString,
    pub redirect_uri: String,
    pub pkce_verifier: SecretString,
    pub state: String,
}

impl fmt::Debug for ExchangeOAuthReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExchangeOAuthReq")
            .field("code", &"[REDACTED]")
            .field("redirect_uri", &self.redirect_uri)
            .field("pkce_verifier", &"[REDACTED]")
            .field("state", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone)]
pub struct ExchangeOAuthRes {
    pub identity: String,
    pub label: String,
    pub grant: TokenGrant,
    pub vendor_meta_json: String,
}

impl fmt::Debug for ExchangeOAuthRes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExchangeOAuthRes")
            .field("identity", &self.identity)
            .field("label", &self.label)
            .field("grant", &self.grant)
            .finish()
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum VendorError {
    #[error("upstream http {status} ({code}): {message}")]
    HttpStatus {
        status: u16,
        code: String,
        message: String,
        retry_after_secs: Option<u64>,
    },

    #[error("invalid grant (permanent={permanent}): {message}")]
    InvalidGrant { permanent: bool, message: String },

    #[error("network error: {0}")]
    Network(String),

    #[error("sign-in code exchange timed out")]
    ExchangeTimedOut,

    #[error("invalid token exchange response: {0}")]
    InvalidExchangeResponse(&'static str),

    #[error("vendor operation not implemented: {0}")]
    NotImplemented(&'static str),

    #[error("vendor error: {0}")]
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorClassification {
    QuotaRefusal {
        retry_after: Option<Duration>,
        model_scoped: bool,
    },
    Cooldown {
        duration: Duration,
        model_scoped: bool,
    },
    Unauthorized,
    Quarantine {
        permanent: bool,
        reason: String,
    },
    Transient,
    Fatal,
}

pub trait VendorAdapter: Send + Sync {
    fn vendor_id(&self) -> Vendor;

    fn complete<'a>(
        &'a self,
        account: &'a AccountRecord,
        req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>>;

    fn complete_with_retry_budget<'a>(
        &'a self,
        account: &'a AccountRecord,
        req: CompleteReq,
        _retry_available: &'a mut bool,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        self.complete(account, req)
    }

    fn refresh<'a>(
        &'a self,
        account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>>;

    fn verify_key<'a>(
        &'a self,
        _key: &'a SecretString,
    ) -> BoxFuture<'a, Result<(), VendorError>> {
        Box::pin(async { Ok(()) })
    }

    fn start_oauth<'a>(
        &'a self,
        req: StartOAuthReq,
    ) -> BoxFuture<'a, Result<StartOAuthRes, VendorError>>;

    fn exchange_oauth<'a>(
        &'a self,
        req: ExchangeOAuthReq,
    ) -> BoxFuture<'a, Result<ExchangeOAuthRes, VendorError>>;

    fn list_models<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<Vec<ModelOption>, VendorError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn static_models(&self) -> Vec<ModelOption> {
        Vec::new()
    }

    fn classify_error(&self, err: &VendorError) -> ErrorClassification {
        default_classify_error(err)
    }
}

pub(crate) fn http_to_vendor_err(err: HttpClientError) -> VendorError {
    VendorError::Network(err.to_string())
}

pub fn default_classify_error(err: &VendorError) -> ErrorClassification {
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
        } => classify_http_status(*status, code, *retry_after_secs),
        VendorError::Network(_) | VendorError::ExchangeTimedOut => ErrorClassification::Transient,
        VendorError::NotImplemented(_)
        | VendorError::Other(_)
        | VendorError::InvalidExchangeResponse(_) => ErrorClassification::Fatal,
    }
}

fn classify_http_status(
    status: u16,
    code: &str,
    retry_after_secs: Option<u64>,
) -> ErrorClassification {
    match status {
        401 => ErrorClassification::Unauthorized,
        429 => ErrorClassification::QuotaRefusal {
            retry_after: retry_after_secs.map(Duration::from_secs),
            model_scoped: false,
        },
        402 => ErrorClassification::QuotaRefusal {
            retry_after: None,
            model_scoped: false,
        },
        400 if code == "credit_balance_too_low" => ErrorClassification::QuotaRefusal {
            retry_after: None,
            model_scoped: false,
        },
        500..=599 => ErrorClassification::Transient,
        _ => ErrorClassification::Fatal,
    }
}

pub struct StubVendorAdapter {
    vendor: Vendor,
}

impl StubVendorAdapter {
    pub fn new(vendor: Vendor) -> Self {
        Self { vendor }
    }
}

impl VendorAdapter for StubVendorAdapter {
    fn vendor_id(&self) -> Vendor {
        self.vendor
    }

    fn complete<'a>(
        &'a self,
        _account: &'a AccountRecord,
        _req: CompleteReq,
    ) -> BoxFuture<'a, Result<CompleteRes, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("complete")) })
    }

    fn refresh<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("refresh")) })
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

#[derive(Default)]
pub struct VendorRegistry {
    adapters: HashMap<Vendor, Arc<dyn VendorAdapter>>,
}

impl VendorRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_placeholders() -> Self {
        let mut registry = Self::new();
        registry.register(Arc::new(StubVendorAdapter::new(Vendor::Codex)));
        registry
    }

    pub fn register(&mut self, adapter: Arc<dyn VendorAdapter>) {
        self.adapters.insert(adapter.vendor_id(), adapter);
    }

    pub fn get(&self, vendor: Vendor) -> Option<Arc<dyn VendorAdapter>> {
        self.adapters.get(&vendor).cloned()
    }
}
