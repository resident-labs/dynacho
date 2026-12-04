use crate::agy::errors::{parse_go_duration_secs, parse_reset_at, safe_message};
use crate::vendor::TurnErrorKind;

pub fn classify_text(raw: &str, now_secs: i64) -> TurnErrorKind {
    let message = safe_message(raw);
    if is_restricted(raw) {
        return TurnErrorKind::Restricted { message };
    }
    if is_usage_limit(raw) {
        let reset_at = parse_claude_reset_at(raw, now_secs);
        return TurnErrorKind::UsageLimit { reset_at, message };
    }
    if is_transient(raw) {
        return TurnErrorKind::Transient { message };
    }
    TurnErrorKind::Other { message }
}

fn is_restricted(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    has_status_code(raw, "403")
        || lower.contains("organization_disabled")
        || lower.contains("account suspended")
        || lower.contains("account restricted")
        || lower.contains("permission_denied")
        || lower.contains("forbidden")
}

fn is_usage_limit(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    has_status_code(raw, "429")
        || lower.contains("rate_limit_error")
        || lower.contains("rate_limit")
        || lower.contains("rate limit")
        || lower.contains("usage limit")
        || lower.contains("quota exceeded")
        || lower.contains("resets_at:")
}

fn is_transient(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    has_status_code(raw, "500")
        || has_status_code(raw, "502")
        || has_status_code(raw, "503")
        || has_status_code(raw, "504")
        || has_status_code(raw, "529")
        || lower.contains("overloaded")
        || lower.contains("connection reset")
        || lower.contains("timed out")
        || lower.contains("claude_closed")
}

fn has_status_code(raw: &str, code: &str) -> bool {
    raw.contains(&format!("status {code}"))
        || raw.contains(&format!("status:{code}"))
        || raw.contains(&format!("HTTP {code}"))
        || raw.contains(&format!("Error: {code}"))
        || raw.contains(&format!("({code})"))
        || raw.contains(&format!("[{code}]"))
        || raw.trim() == code
}

pub fn parse_claude_reset_at(raw: &str, now_secs: i64) -> Option<i64> {
    if let Some(after) = find_after(raw, "resets_at:") {
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(ts) = digits.parse::<i64>() {
            return Some(if ts > 1_000_000_000_000 { ts / 1000 } else { ts });
        }
    }
    if let Some(after) = find_after(raw, "reset after ") {
        let compact: String = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == ' ')
            .filter(|c| !c.is_whitespace())
            .collect();
        if let Some(secs) = parse_go_duration_secs(&compact) {
            return now_secs.checked_add(secs);
        }
    }
    parse_reset_at(raw, now_secs)
}

fn find_after<'a>(text: &'a str, needle: &str) -> Option<&'a str> {
    let idx = text.find(needle)?;
    Some(&text[idx + needle.len()..])
}
