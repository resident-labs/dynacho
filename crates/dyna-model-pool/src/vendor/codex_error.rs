use std::time::Duration;

use crate::store::AccountRecord;
use crate::vendor::codex::CODEX_STREAM_TRUNCATED_CODE;
use crate::vendor::{ErrorClassification, VendorError};

const DEFAULT_CAPACITY_COOLDOWN_SECS: u64 = 15;
const MAX_CAPACITY_COOLDOWN_SECS: u64 = 60;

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
        let secs = capacity_cooldown_secs(retry_after_secs);
        return ErrorClassification::Cooldown {
            duration: Duration::from_secs(secs),
            model_scoped: true,
        };
    }
    if status == 429
        || status == 402
        || lower == "usage_limit_reached"
        || lower == "insufficient_balance"
    {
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

fn capacity_cooldown_secs(retry_after_secs: Option<u64>) -> u64 {
    retry_after_secs
        .unwrap_or(DEFAULT_CAPACITY_COOLDOWN_SECS)
        .min(MAX_CAPACITY_COOLDOWN_SECS)
}
