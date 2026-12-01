pub fn device_name_from_user_agent(ua: &str) -> String {
    let lower = ua.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return "Browser".to_owned();
    }
    let browser = detect_browser(&lower);
    let os = detect_os(&lower);
    match (browser, os) {
        (Some(b), Some(o)) => format!("{b} on {o}"),
        (None, Some(o)) => o.to_owned(),
        (Some(b), None) => b.to_owned(),
        (None, None) => "Browser".to_owned(),
    }
}

fn detect_browser(lower: &str) -> Option<&'static str> {
    if lower.contains("edg/") || lower.contains("edgios") || lower.contains("edga") {
        Some("Edge")
    } else if lower.contains("opr/") || lower.contains("opera") {
        Some("Opera")
    } else if lower.contains("firefox") || lower.contains("fxios") {
        Some("Firefox")
    } else if lower.contains("crios") || lower.contains("chrome/") {
        Some("Chrome")
    } else if lower.contains("safari/") {
        Some("Safari")
    } else {
        None
    }
}

fn detect_os(lower: &str) -> Option<&'static str> {
    if lower.contains("iphone") {
        Some("iPhone")
    } else if lower.contains("ipad") {
        Some("iPad")
    } else if lower.contains("android") {
        Some("Android")
    } else if lower.contains("macintosh") || lower.contains("mac os x") {
        Some("Mac")
    } else if lower.contains("windows") {
        Some("Windows")
    } else if lower.contains("cros") {
        Some("Chromebook")
    } else if lower.contains("linux") {
        Some("Linux")
    } else {
        None
    }
}
