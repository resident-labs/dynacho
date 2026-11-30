use std::net::SocketAddr;
use std::sync::Arc;

use dyna_room::types::SessionState;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::api::RoomsState;
use crate::host::{Host, HostError, decode, encode};
use crate::models::PreModelPayload;
use crate::store;
use crate::tools::{self, ToolTarget};
use crate::wake;

const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;

pub(crate) struct BridgeHandle {
    pub addr: SocketAddr,
    _shutdown: oneshot::Sender<()>,
}

pub(crate) struct BridgeHttpReq {
    pub method: String,
    pub path: String,
    pub auth_header: Option<String>,
    pub body: Vec<u8>,
}

pub(crate) struct BridgeHttpRes {
    pub status: u16,
    pub body: Value,
}

#[derive(Deserialize)]
struct BridgeToolReq {
    tool_name: String,
    #[serde(default)]
    arguments: Value,
}

pub(crate) async fn spawn_bridge<H: Host + 'static>(
    bind_addr: &str,
    state: Arc<RoomsState>,
    host: Arc<H>,
) -> Result<BridgeHandle, HostError> {
    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|err| HostError::new("bridge_bind", err.to_string()))?;
    let addr = listener
        .local_addr()
        .map_err(|err| HostError::new("bridge_addr", err.to_string()))?;
    let (tx, mut rx) = oneshot::channel();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let state = Arc::clone(&state);
                    let host = Arc::clone(&host);
                    tokio::spawn(async move {
                        let _ = serve_connection(stream, &state, &*host).await;
                    });
                }
            }
        }
    });
    Ok(BridgeHandle { addr, _shutdown: tx })
}

async fn serve_connection<H: Host + ?Sized>(
    mut stream: TcpStream,
    state: &RoomsState,
    host: &H,
) -> Result<(), HostError> {
    let req = match read_http_request(&mut stream).await {
        Ok(req) => req,
        Err(err) => {
            write_http_response(&mut stream, 400, &json!({"error": err.message})).await?;
            return Ok(());
        }
    };
    let res = handle_bridge_request(state, host, req).await;
    write_http_response(&mut stream, res.status, &res.body).await
}

pub(crate) async fn handle_bridge_request<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    req: BridgeHttpReq,
) -> BridgeHttpRes {
    if req.method != "POST" {
        return BridgeHttpRes {
            status: 405,
            body: json!({"error": "method not allowed"}),
        };
    }
    let (room_id, session_id) = match authenticate_token(host, req.auth_header.as_deref()).await {
        Ok(ids) => ids,
        Err(err) => {
            return BridgeHttpRes {
                status: 401,
                body: json!({"code": err.code, "error": err.message}),
            };
        }
    };
    match req.path.as_str() {
        "/bridge/tool" => handle_tool(state, host, &room_id, &session_id, &req.body).await,
        "/bridge/pre_model" => handle_pre_model(state, host, &session_id, &req.body).await,
        _ => BridgeHttpRes {
            status: 404,
            body: json!({"error": "not found"}),
        },
    }
}

pub(crate) async fn authenticate_token<H: Host + ?Sized>(
    host: &H,
    auth_header: Option<&str>,
) -> Result<(String, String), HostError> {
    let raw = auth_header
        .and_then(|h| h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| HostError::new("unauthorized", "missing bearer token"))?;
    let Some(token_v) = store::get_token(host, raw).await? else {
        return Err(HostError::new("unauthorized", "invalid bridge token"));
    };
    if token_v.value.revoked {
        return Err(HostError::new("unauthorized", "bridge token revoked"));
    }
    let Some(tree_v) = store::get_tree(host, &token_v.value.room_id).await? else {
        return Err(HostError::new("unauthorized", "room not found"));
    };
    let Some(sess) = tree_v.value.sessions.get(&token_v.value.session_id) else {
        return Err(HostError::new("unauthorized", "session not found"));
    };
    if sess.state == SessionState::Closed {
        return Err(HostError::new("unauthorized", "session is closed"));
    }
    Ok((token_v.value.room_id, token_v.value.session_id))
}

async fn handle_tool<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    room_id: &str,
    session_id: &str,
    body: &[u8],
) -> BridgeHttpRes {
    let parsed: Result<BridgeToolReq, _> = serde_json::from_slice(body);
    let Ok(req) = parsed else {
        return BridgeHttpRes {
            status: 400,
            body: json!({"error": "invalid tool request json"}),
        };
    };
    let target = ToolTarget {
        room_id,
        session_id,
        tool_name: &req.tool_name,
    };
    match tools::invoke_tool_for_session(state, host, target, req.arguments).await {
        Ok(res) => BridgeHttpRes {
            status: 200,
            body: encode(&res).unwrap_or(Value::Null),
        },
        Err(err) => BridgeHttpRes {
            status: 400,
            body: json!({"code": err.code, "error": err.message}),
        },
    }
}

async fn handle_pre_model<H: Host + ?Sized>(
    state: &RoomsState,
    host: &H,
    session_id: &str,
    body: &[u8],
) -> BridgeHttpRes {
    let value: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => {
            return BridgeHttpRes {
                status: 400,
                body: json!({"error": "invalid pre_model json"}),
            };
        }
    };
    let mut payload: PreModelPayload = match decode(value) {
        Ok(p) => p,
        Err(err) => {
            return BridgeHttpRes {
                status: 400,
                body: json!({"code": err.code, "error": err.message}),
            };
        }
    };
    payload.session_id = session_id.to_owned();
    match wake::on_pre_model_bridge(state, host, payload).await {
        Ok(res) => BridgeHttpRes {
            status: 200,
            body: encode(&res).unwrap_or(Value::Null),
        },
        Err(err) => BridgeHttpRes {
            status: 500,
            body: json!({"code": err.code, "error": err.message}),
        },
    }
}

async fn read_http_request(stream: &mut TcpStream) -> Result<BridgeHttpReq, HostError> {
    let mut buf = Vec::with_capacity(1024);
    let header_end = loop {
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(HostError::new("bad_request", "headers too large"));
        }
        let mut chunk = [0u8; 1024];
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|err| HostError::new("io", err.to_string()))?;
        if n == 0 {
            return Err(HostError::new("bad_request", "unexpected EOF"));
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
    };
    let (method, path, auth_header, content_length) = parse_headers(&buf[..header_end])?;
    if content_length > MAX_BODY_BYTES {
        return Err(HostError::new("bad_request", "body too large"));
    }
    let body_start = header_end + 4;
    let mut body = buf[body_start..].to_vec();
    while body.len() < content_length {
        let mut chunk = vec![0u8; (content_length - body.len()).min(8192)];
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|err| HostError::new("io", err.to_string()))?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    Ok(BridgeHttpReq {
        method,
        path,
        auth_header,
        body,
    })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_headers(raw: &[u8]) -> Result<(String, String, Option<String>, usize), HostError> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| HostError::new("bad_request", "invalid utf-8 headers"))?;
    let mut lines = text.split("\r\n");
    let first = lines
        .next()
        .ok_or_else(|| HostError::new("bad_request", "empty request"))?;
    let mut parts = first.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| HostError::new("bad_request", "missing method"))?
        .to_owned();
    let path = parts
        .next()
        .ok_or_else(|| HostError::new("bad_request", "missing path"))?
        .to_owned();
    let mut auth_header = None;
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("authorization") {
                auth_header = Some(val.trim().to_owned());
            } else if name.eq_ignore_ascii_case("content-length") {
                content_length = val
                    .trim()
                    .parse()
                    .map_err(|_| HostError::new("bad_request", "invalid Content-Length"))?;
            }
        }
    }
    Ok((method, path, auth_header, content_length))
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    body: &Value,
) -> Result<(), HostError> {
    let bytes = serde_json::to_vec(body)
        .map_err(|err| HostError::new("serialize", err.to_string()))?;
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    stream
        .write_all(head.as_bytes())
        .await
        .map_err(|err| HostError::new("io", err.to_string()))?;
    stream
        .write_all(&bytes)
        .await
        .map_err(|err| HostError::new("io", err.to_string()))
}
