use std::time::Duration;

use crate::host::HostError;
use crate::vendor::{TurnErrorKind, account_restriction_diagnostic};

const MAX_MESSAGE_CHARS: usize = 4096;

const RESTRICTED_MARKERS: [&str; 4] = [
    "PERMISSION_DENIED",
    "VALIDATION_REQUIRED",
    "TOS_VIOLATION",
    "SUBSCRIPTION_REQUIRED",
];

const TRANSIENT_MARKERS: [&str; 3] = ["UNAVAILABLE", "DEADLINE_EXCEEDED", "INTERNAL"];

const SECRET_KEYS: [&str; 7] = [
    "access_token",
    "api_key",
    "authorization",
    "credential",
    "password",
    "secret",
    "token",
];

pub(super) fn classify_completion(answer: &str, now_secs: i64) -> Option<TurnErrorKind> {
    let warning = answer.trim().strip_prefix('⚠')?;
    let warning = warning.strip_prefix('\u{fe0f}').unwrap_or(warning);
    let countdown = warning
        .strip_prefix(" Individual quota reached. Please upgrade your subscription to increase your limits. Resets in ")?
        .strip_suffix('.')?;
    let mut remaining = countdown;
    for unit in ['h', 'm', 's'] {
        if let Some((digits, tail)) = remaining.split_once(unit) {
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            remaining = tail;
        }
    }
    if !remaining.is_empty() {
        return None;
    }
    let retry_after_secs = parse_go_duration_secs(countdown)?;
    Some(TurnErrorKind::UsageLimit {
        reset_at: now_secs.checked_add(retry_after_secs),
        message: format!(
            "Antigravity reports that your individual quota was reached and will reset in {countdown}."
        ),
    })
}

pub fn classify_error(error: &HostError, now_secs: i64) -> TurnErrorKind {
    let text = &error.message;
    let message = safe_message(&error.to_string());
    let lower = text.to_ascii_lowercase();
    if error.code == "acp_403" || account_restriction_diagnostic(&lower) || is_restricted(text) {
        return TurnErrorKind::Restricted { message };
    }
    if error.code == "acp_429" {
        return TurnErrorKind::UsageLimit {
            reset_at: parse_reset_at(text, now_secs),
            message,
        };
    }
    if has_http_code(text, "429")
        || [
            "resource_exhausted",
            "quota_exhausted",
            "rate_limit_exceeded",
            "quota reached",
            "quota exceeded",
            "quota exhausted",
            "rate limit",
            "usage limit",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return TurnErrorKind::Other { message };
    }
    if is_broken_session(text) {
        return TurnErrorKind::BrokenSession { message };
    }
    if is_transient(text) {
        return TurnErrorKind::Transient { message };
    }
    TurnErrorKind::Other { message }
}

pub(super) fn is_restricted(text: &str) -> bool {
    RESTRICTED_MARKERS.iter().any(|m| text.contains(m)) || has_http_code(text, "403")
}

fn is_broken_session(text: &str) -> bool {
    text.contains("INVALID_THINKING_SIGNATURE")
        || (text.contains("thinking")
            && text.contains("signature")
            && (text.contains("Invalid") || text.contains("Field required")))
}

fn is_transient(text: &str) -> bool {
    TRANSIENT_MARKERS.iter().any(|m| text.contains(m))
        || has_http_code(text, "500")
        || has_http_code(text, "502")
        || has_http_code(text, "503")
        || has_http_code(text, "504")
}

pub(crate) fn has_http_code(text: &str, code: &str) -> bool {
    if text.trim() == code {
        return true;
    }
    let mut after_status = false;
    for token in text
        .split(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '-'))
        .filter(|token| !token.is_empty())
    {
        if after_status && token == code {
            return true;
        }
        after_status = ["http", "status", "code", "error"]
            .iter()
            .any(|prefix| token.eq_ignore_ascii_case(prefix));
    }
    false
}

pub fn parse_reset_at(text: &str, now_secs: i64) -> Option<i64> {
    if let Some(after) = find_after(text, "quotaResetTimeStamp:")
        && let Some(ts) = parse_rfc3339_utc(take_token(after.trim_start()))
        && ts > now_secs
    {
        return Some(ts);
    }
    for prefix in ["quotaResetDelay:", "retryDelay:", "Resets in "] {
        if let Some(after) = find_after(text, prefix)
            && let Some(secs) =
                parse_go_duration_secs(take_token(after.trim_start()).trim_end_matches('.'))
            && let Some(ts) = now_secs.checked_add(secs)
        {
            return Some(ts);
        }
    }
    None
}

fn find_after<'a>(text: &'a str, needle: &str) -> Option<&'a str> {
    let idx = text.find(needle)?;
    Some(&text[idx + needle.len()..])
}

fn take_token(s: &str) -> &str {
    let end = s
        .find(|c: char| c.is_whitespace() || matches!(c, ']' | ',' | ')' | '"' | '\''))
        .unwrap_or(s.len());
    &s[..end]
}

pub fn parse_go_duration_secs(raw: &str) -> Option<i64> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut total = Duration::ZERO;
    while i < bytes.len() {
        let num_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        let value: f64 = raw[num_start..i].parse().ok()?;
        let (mult_secs, unit_len) = match_duration_unit(&raw[i..])?;
        let part = Duration::try_from_secs_f64(value * mult_secs).ok()?;
        total = total.checked_add(part)?;
        i += unit_len;
    }
    let rounded = total
        .as_secs()
        .checked_add(u64::from(total.subsec_nanos() > 0))?;
    i64::try_from(rounded).ok().filter(|&secs| secs > 0)
}

fn match_duration_unit(rest: &str) -> Option<(f64, usize)> {
    for (unit, seconds) in [
        ("ms", 0.001),
        ("us", 0.000_001),
        ("µs", 0.000_001),
        ("μs", 0.000_001),
        ("ns", 0.000_000_001),
        ("h", 3600.0),
        ("m", 60.0),
        ("s", 1.0),
    ] {
        if rest.starts_with(unit) {
            return Some((seconds, unit.len()));
        }
    }
    None
}

fn parse_rfc3339_utc(raw: &str) -> Option<i64> {
    let s = raw.strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let (time, fraction) = time.split_once('.').unwrap_or((time, "0"));
    if [date.len(), time.len()] != [10, 8]
        || fraction.is_empty()
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let [year, month, day] = split_fixed_digits(date, '-', [4, 2, 2])?;
    let [hour, min, sec] = split_fixed_digits(time, ':', [2, 2, 2])?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        _ => return None,
    };
    if !(1..=days_in_month).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let days = days_from_civil(i64::from(year), month, day);
    let partial = i64::from(fraction.bytes().any(|b| b != b'0'));
    Some(days * 86_400 + i64::from(hour * 3600 + min * 60 + sec) + partial)
}

fn split_fixed_digits(s: &str, separator: char, widths: [usize; 3]) -> Option<[u32; 3]> {
    let mut parts = s.split(separator);
    let mut numbers = [0; 3];
    for (slot, width) in numbers.iter_mut().zip(widths) {
        let part = parts.next()?;
        if part.len() != width || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *slot = part.parse().ok()?;
    }
    parts.next().is_none().then_some(numbers)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn safe_message(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let redacted = redact_tokens(&redact_urls(&cleaned));
    let mut out = String::new();
    for ch in redacted.chars().take(MAX_MESSAGE_CHARS) {
        out.push(ch);
    }
    out.trim().to_owned()
}

fn redact_urls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = find_http_scheme(rest) {
        out.push_str(&rest[..idx]);
        let tail = &rest[idx..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\''))
            .unwrap_or(tail.len());
        let (candidate, trailing) = split_trailing_punct(&tail[..end]);
        out.push_str(&strip_url_sensitive(candidate));
        out.push_str(trailing);
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn find_http_scheme(s: &str) -> Option<usize> {
    let lower = s.to_ascii_lowercase();
    match (lower.find("https://"), lower.find("http://")) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn split_trailing_punct(s: &str) -> (&str, &str) {
    let trimmed = s.trim_end_matches([')', ',', '.', ';', '!', '?']);
    (trimmed, &s[trimmed.len()..])
}

fn strip_url_sensitive(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return "[REDACTED_URL]".to_owned();
    };
    let scheme = &url[..scheme_end];
    let after = &url[scheme_end + 3..];
    let cut = after.find(['?', '#']).unwrap_or(after.len());
    let base = &after[..cut];
    let slash = base.find('/').unwrap_or(base.len());
    let authority = &base[..slash];
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if host.is_empty() {
        return "[REDACTED_URL]".to_owned();
    }
    format!("{scheme}://{host}{}", &base[slash..])
}

fn redact_tokens(input: &str) -> String {
    let mut words = Vec::new();
    let mut prev_auth = false;
    for word in input.split(' ') {
        if prev_auth && !word.is_empty() {
            words.push("[REDACTED]".to_owned());
            prev_auth = false;
            continue;
        }
        prev_auth = word.eq_ignore_ascii_case("bearer") || word.eq_ignore_ascii_case("basic");
        words.push(redact_word(word));
    }
    words.join(" ")
}

fn redact_word(word: &str) -> String {
    let trimmed = word.trim_matches(|c: char| matches!(c, ',' | ';' | ')' | '(' | '"' | '\''));
    if trimmed.starts_with("sk-") && trimmed.len() >= 19 {
        return word.replace(trimmed, "[REDACTED]");
    }
    let lower = word.to_ascii_lowercase();
    for key in SECRET_KEYS {
        if let Some(pos) = lower.find(key) {
            let after = &word[pos + key.len()..];
            if let Some(sep) = after.find(['=', ':']) {
                let prefix = &word[..pos + key.len() + sep + 1];
                return format!("{prefix}[REDACTED]");
            }
        }
    }
    word.to_owned()
}
