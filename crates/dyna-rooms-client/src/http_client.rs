use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HttpResponse {
    pub status: u16,
    pub body: Value,
}

pub(crate) async fn post_json(
    base_url: &str,
    path: &str,
    token: &str,
    body: &Value,
) -> Result<HttpResponse, String> {
    let (addr, host_header, prefix) = parse_base_url(base_url)?;
    let full_path = format!("{prefix}{path}");
    let payload = serde_json::to_vec(body).map_err(|err| err.to_string())?;
    let mut stream = TcpStream::connect(&addr)
        .await
        .map_err(|err| format!("bridge connect failed: {err}"))?;
    let req = format!(
        "POST {full_path} HTTP/1.1\r\nHost: {host_header}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|err| format!("bridge write failed: {err}"))?;
    stream
        .write_all(&payload)
        .await
        .map_err(|err| format!("bridge write failed: {err}"))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .await
        .map_err(|err| format!("bridge read failed: {err}"))?;
    parse_http_response(&raw)
}

pub(crate) fn parse_base_url(base_url: &str) -> Result<(String, String, String), String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let without_scheme = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| "DYNA_ROOMS_URL must start with http://".to_owned())?;
    let (host_port, prefix) = match without_scheme.split_once('/') {
        Some((hp, rest)) => (hp, format!("/{rest}")),
        None => (without_scheme, String::new()),
    };
    if host_port.is_empty() {
        return Err("DYNA_ROOMS_URL is missing host".to_owned());
    }
    let addr = if host_port.contains(':') {
        host_port.to_owned()
    } else {
        format!("{host_port}:80")
    };
    Ok((addr, host_port.to_owned(), prefix))
}

fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response".to_owned())?;
    let head = std::str::from_utf8(&raw[..split]).map_err(|err| err.to_string())?;
    let status_line = head
        .lines()
        .next()
        .ok_or_else(|| "empty HTTP response".to_owned())?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| "invalid HTTP status code".to_owned())?;
    let body_bytes = &raw[split + 4..];
    let body = if body_bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(body_bytes).map_err(|err| err.to_string())?
    };
    Ok(HttpResponse { status, body })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::net::TcpListener;

    #[test]
    fn parses_http_base_url() {
        let (addr, host, prefix) = parse_base_url("http://127.0.0.1:9999/").unwrap();
        assert_eq!(addr, "127.0.0.1:9999");
        assert_eq!(host, "127.0.0.1:9999");
        assert_eq!(prefix, "");
    }

    #[tokio::test]
    async fn posts_json_with_bearer_header() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(req.contains("POST /bridge/tool HTTP/1.1"));
            assert!(req.contains("Authorization: Bearer tok-secret"));
            let body = r#"{"ok":true}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let res = post_json(
            &format!("http://{addr}"),
            "/bridge/tool",
            "tok-secret",
            &json!({"tool_name": "post"}),
        )
        .await
        .unwrap();
        assert_eq!(res.status, 200);
        assert_eq!(res.body, json!({"ok": true}));
        server.await.unwrap();
    }
}
