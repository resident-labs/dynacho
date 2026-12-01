pub(crate) fn parse_loopback_url(url: &str) -> Option<(u16, String)> {
    let trimmed = url.trim();
    let lower = trimmed.to_ascii_lowercase();
    let prefix_len = if lower.starts_with("http://127.0.0.1:") {
        "http://127.0.0.1:".len()
    } else if lower.starts_with("http://localhost:") {
        "http://localhost:".len()
    } else {
        return None;
    };
    let after = &trimmed[prefix_len..];
    let split_idx = after
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(after.len());
    if split_idx == 0 {
        return None;
    }
    let port = after[..split_idx].parse::<u16>().ok()?;
    let rest = after[split_idx..].to_owned();
    Some((port, rest))
}

pub(crate) fn rewrite_loopback_url(url: &str, target_port: u16) -> Option<String> {
    let (_, rest) = parse_loopback_url(url)?;
    Some(format!("http://host.containers.internal:{target_port}{rest}"))
}
