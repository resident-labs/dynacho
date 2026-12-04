use crate::agy::errors::{has_http_code, safe_message};
use crate::host::HostError;
use crate::vendor::TurnErrorKind;

pub fn classify_error(error: &HostError) -> TurnErrorKind {
    let message = safe_message(&error.to_string());
    let text = error.message.to_ascii_lowercase();
    if error.code == "acp_403"
        || has_http_code(&text, "403")
        || [
            "forbidden",
            "tos_violation",
            "account suspended",
            "account restricted",
            "permission denied",
        ]
        .iter()
        .any(|marker| text.contains(marker))
    {
        return TurnErrorKind::Restricted { message };
    }
    if error.code == "acp_-31001" {
        return TurnErrorKind::UsageLimit {
            reset_at: None,
            message,
        };
    }
    if ["402", "429"].iter().any(|code| has_http_code(&text, code))
        || [
            "rate limit",
            "rate_limited",
            "usage limit",
            "usage_limit",
            "payment required",
            "payment_required",
            "budget",
            "quota",
            "credit",
        ]
        .iter()
        .any(|marker| text.contains(marker))
    {
        return TurnErrorKind::Other { message };
    }
    if matches!(
        error.code.as_str(),
        "acp_500" | "acp_502" | "acp_503" | "acp_504"
    ) || ["500", "502", "503", "504"]
        .iter()
        .any(|code| has_http_code(&text, code))
        || [
            "unavailable",
            "deadline_exceeded",
            "connection reset",
            "timed out",
            "transport",
        ]
        .iter()
        .any(|marker| text.contains(marker))
    {
        return TurnErrorKind::Transient { message };
    }
    TurnErrorKind::Other { message }
}
