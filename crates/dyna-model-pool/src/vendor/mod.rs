use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use nacho_kernel::BoxFuture;
use thiserror::Error;

use crate::store::{AccountRecord, TokenGrant, Vendor};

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

    fn refresh<'a>(
        &'a self,
        account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>>;

    fn classify_error(&self, err: &VendorError) -> ErrorClassification {
        default_classify_error(err)
    }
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
        VendorError::Network(_) => ErrorClassification::Transient,
        VendorError::NotImplemented(_) | VendorError::Other(_) => ErrorClassification::Fatal,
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
        400 if code == "credit_balance_too_low" => ErrorClassification::Cooldown {
            duration: Duration::from_secs(30 * 60),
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

    fn refresh<'a>(
        &'a self,
        _account: &'a AccountRecord,
    ) -> BoxFuture<'a, Result<RefreshOutcome, VendorError>> {
        Box::pin(async { Err(VendorError::NotImplemented("refresh")) })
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
        registry.register(Arc::new(StubVendorAdapter::new(Vendor::Claude)));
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
