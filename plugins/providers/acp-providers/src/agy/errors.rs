use crate::vendor::TurnErrorKind;

const MAX_MESSAGE_CHARS: usize = 4096;

const RESTRICTED_MARKERS: [&str; 5] = [
    "PERMISSION_DENIED",
    "VALIDATION_REQUIRED",
    "TOS_VIOLATION",
    "SUBSCRIPTION_REQUIRED",
    "Error 403",
];

const QUOTA_MARKERS: [&str; 4] = [
    "RESOURCE_EXHAUSTED",
    "QUOTA_EXHAUSTED",
    "RATE_LIMIT_EXCEEDED",
    "Error 429",
];

const TRANSIENT_MARKERS: [&str; 7] = [
    "Error 500",
    "Error 502",
    "Error 503",
    "Error 504",
    "UNAVAILABLE",
    "DEADLINE_EXCEEDED",
    "INTERNAL",
];

const SECRET_KEYS: [&str; 7] = [
    "access_token",
    "api_key",
    "authorization",
    "credential",
    "password",
    "secret",
    "token",
];

pub(super) fn classify_completion(answer: &str) -> Option<String> {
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
    if !remaining.is_empty() || parse_go_duration_secs(countdown).is_none() {
        return None;
    }
    Some(format!("Antigravity reports that your individual quota was reached and will reset in {countdown}."))
}

pub fn classify_text(text: &str, now_secs: i64) -> TurnErrorKind {
    let redacted = safe_message(text);
    if is_restricted(text) {
        return TurnErrorKind::Restricted { message: redacted };
    }
    if is_broken_session(text) {
        return TurnErrorKind::BrokenSession { message: redacted };
    }
    if is_quota_limit(text) {
        return TurnErrorKind::UsageLimit {
            reset_at: parse_reset_at(text, now_secs),
            message: redacted,
        };
    }
    if is_transient(text) {
        return TurnErrorKind::Transient { message: redacted };
    }
    TurnErrorKind::Other { message: redacted }
}

fn is_restricted(text: &str) -> bool {
    text.starts_with("acp_403:")
        || RESTRICTED_MARKERS.iter().any(|m| text.contains(m))
        || has_http_code(text, "403")
}

fn is_broken_session(text: &str) -> bool {
    text.contains("INVALID_THINKING_SIGNATURE")
        || (text.contains("thinking")
            && text.contains("signature")
            && (text.contains("Invalid") || text.contains("Field required")))
}

fn is_quota_limit(text: &str) -> bool {
    QUOTA_MARKERS.iter().any(|m| text.contains(m)) || has_http_code(text, "429")
}

fn is_transient(text: &str) -> bool {
    TRANSIENT_MARKERS.iter().any(|m| text.contains(m))
        || has_http_code(text, "500")
        || has_http_code(text, "502")
        || has_http_code(text, "503")
        || has_http_code(text, "504")
}

fn has_http_code(text: &str, code: &str) -> bool {
    text.contains(&format!("(code {code})"))
        || text.contains(&format!("status {code}"))
        || text.contains(&format!("HTTP {code}"))
        || text.trim() == code
}

pub fn parse_reset_at(text: &str, now_secs: i64) -> Option<i64> {
    if let Some(after) = find_after(text, "quotaResetTimeStamp:") {
        let token = take_token(after);
        if let Some(ts) = parse_rfc3339_utc(token) {
            return Some(ts);
        }
    }
    for prefix in ["quotaResetDelay:", "retryDelay:", "Resets in "] {
        if let Some(after) = find_after(text, prefix)
            && let Some(secs) = parse_go_duration_secs(after)
        {
            return Some(now_secs + secs);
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
    let mut total_ms: f64 = 0.0;
    let mut matched = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        let num_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        let value: f64 = raw[num_start..i].parse().ok()?;
        let (mult_ms, unit_len) = match_duration_unit(&raw[i..])?;
        total_ms += value * mult_ms;
        i += unit_len;
        matched = true;
    }
    if !matched || total_ms <= 0.0 {
        return None;
    }
    Some((total_ms / 1000.0).ceil() as i64)
}

fn match_duration_unit(rest: &str) -> Option<(f64, usize)> {
    for (unit, mult) in [
        ("ms", 1.0),
        ("us", 0.001),
        ("µs", 0.001),
        ("μs", 0.001),
        ("ns", 0.000_001),
        ("h", 3_600_000.0),
        ("m", 60_000.0),
        ("s", 1000.0),
    ] {
        if rest.starts_with(unit) {
            return Some((mult, unit.len()));
        }
    }
    None
}

pub fn parse_rfc3339_utc(raw: &str) -> Option<i64> {
    let s = raw.trim().strip_suffix('Z')?;
    let (date, time_part) = s.split_once('T')?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    if d.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let time_base = time_part.split('.').next()?;
    let mut t = time_base.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let min: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.parse().ok()?;
    if t.next().is_some() || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + min * 60 + sec)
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
