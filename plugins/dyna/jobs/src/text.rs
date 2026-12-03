pub(crate) fn tail_lossy(bytes: &[u8], n: usize) -> (String, bool) {
    let start = bytes.len().saturating_sub(n);
    (
        String::from_utf8_lossy(&bytes[start..]).into_owned(),
        bytes.len() > n,
    )
}

pub(crate) fn output_page(
    mut bytes: &[u8],
    mut budget: usize,
    active: bool,
) -> (String, usize, bool) {
    let mut text = String::new();
    let total = bytes.len();
    loop {
        let (valid, invalid_len) = match std::str::from_utf8(bytes) {
            Ok(valid) => (valid, None),
            Err(error) => (
                std::str::from_utf8(&bytes[..error.valid_up_to()]).unwrap(),
                error.error_len(),
            ),
        };
        let end = valid.floor_char_boundary(budget);
        text.push_str(&valid[..end]);
        bytes = &bytes[end..];
        budget -= end;
        if end < valid.len() {
            return (text, total - bytes.len(), true);
        }
        if bytes.is_empty() || (active && invalid_len.is_none()) {
            return (text, total - bytes.len(), false);
        }
        let replacement = char::REPLACEMENT_CHARACTER;
        if budget < replacement.len_utf8() {
            return (text, total - bytes.len(), true);
        }
        text.push(replacement);
        budget -= replacement.len_utf8();
        bytes = &bytes[invalid_len.unwrap_or(bytes.len())..];
    }
}

pub(crate) fn clip(text: &str, n: usize) -> String {
    let mut out: String = text.chars().take(n).collect();
    if text.chars().count() > n {
        out.push('…');
    }
    out
}

pub(crate) fn format_duration(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, secs % 3600 / 60)
    }
}
