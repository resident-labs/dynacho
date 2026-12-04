use crate::agy::errors::safe_message;
use crate::host::HostError;
use crate::vendor::TurnErrorKind;

pub fn classify_error(error: &HostError) -> TurnErrorKind {
    let message = safe_message(&error.to_string());
    let text = error.message.to_ascii_lowercase();
    if error.code == "acp_403"
        || [
            "http 403",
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
    // Vibe 3.1.5 maps RATE_LIMIT to this ACP code, with provider/model data
    // but no reset. PAYMENT_REQUIRED instead becomes generic InternalError.
    if error.code == "acp_-31001" {
        return TurnErrorKind::UsageLimit {
            reset_at: None,
            message,
        };
    }
    if matches!(
        error.code.as_str(),
        "acp_500" | "acp_502" | "acp_503" | "acp_504"
    ) || [
        "http 500",
        "http 502",
        "http 503",
        "http 504",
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
