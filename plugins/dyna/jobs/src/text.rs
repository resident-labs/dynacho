pub(crate) fn tail_lossy(bytes: &[u8], n: usize) -> (String, bool) {
    let start = bytes.len().saturating_sub(n);
    (
        String::from_utf8_lossy(&bytes[start..]).into_owned(),
        bytes.len() > n,
    )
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
