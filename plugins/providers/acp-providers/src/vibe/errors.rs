use serde_json::Value;

use crate::agy::errors::{parse_reset_at, parse_rfc3339_utc, safe_message};
use crate::vendor::TurnErrorKind;

#[derive(Debug, Clone, PartialEq)]
pub struct AccountBudget {
    pub usage_percentage: f64,
    pub reset_at: Option<i64>,
}

pub fn parse_account_budget(account_view: &Value) -> Option<AccountBudget> {
    let budget = account_view.get("budget")?;
    let usage_percentage = budget.get("usage_percentage")?.as_f64()?;
    let reset_at = budget.get("reset_at").and_then(|val| {
        val.as_i64()
            .or_else(|| val.as_str().and_then(parse_rfc3339_utc))
    });
    Some(AccountBudget {
        usage_percentage,
        reset_at,
    })
}

pub fn classify_error(raw: &str, account_view: Option<&Value>, now_secs: i64) -> TurnErrorKind {
    let message = safe_message(raw);
    if is_restricted(raw) {
        return TurnErrorKind::Restricted { message };
    }
    let budget = account_view.and_then(parse_account_budget);
    if let Some(b) = &budget
        && b.usage_percentage >= 100.0
    {
        return TurnErrorKind::UsageLimit {
            reset_at: b.reset_at,
            message,
        };
    }
    if is_usage_limit(raw) {
        let reset_at = budget
            .and_then(|b| b.reset_at)
            .or_else(|| parse_reset_at(raw, now_secs));
        return TurnErrorKind::UsageLimit { reset_at, message };
    }
    if is_transient(raw) {
        return TurnErrorKind::Transient { message };
    }
    TurnErrorKind::Other { message }
}

fn is_restricted(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    raw.contains("403")
        || raw.contains("FORBIDDEN")
        || raw.contains("TOS_VIOLATION")
        || lower.contains("account suspended")
        || lower.contains("account restricted")
        || lower.contains("permission denied")
}

fn is_usage_limit(raw: &str) -> bool {
    if raw.contains("-31001")
        || raw.contains("RATE_LIMITED")
        || raw.contains("USAGE_LIMIT")
        || raw.contains("PAYMENT_REQUIRED")
        || raw.contains("429")
        || raw.contains("402")
    {
        return true;
    }
    let lower = raw.to_ascii_lowercase();
    lower.contains("rate limit")
        || lower.contains("usage limit")
        || lower.contains("budget")
        || lower.contains("quota")
        || lower.contains("credit")
        || lower.contains("payment")
}

fn is_transient(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    raw.contains("500")
        || raw.contains("502")
        || raw.contains("503")
        || raw.contains("504")
        || raw.contains("UNAVAILABLE")
        || raw.contains("DEADLINE_EXCEEDED")
        || lower.contains("connection reset")
        || lower.contains("timed out")
        || lower.contains("transport")
}
