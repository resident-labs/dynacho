use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderName, Request, StatusCode, header, request::Builder};
use dyna_connect::TOPIC_ROUTES_UPDATED;
use dynacho_host::build_connect_router;
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use nacho_contracts::{services, topics};
use nacho_kernel::Payload;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Error, Message, client::IntoClientRequest};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tower::ServiceExt;

use super::{
    FakeRelay, TEST_HOST, TEST_MACHINE_ID, TEST_ORIGIN, TEST_STATIC_TOKEN, TestBrowserKey,
    boot_linked_host, run_mint_and_exchange, send,
};

pub(super) const STATUS_RPC: &str =
    r#"{"jsonrpc":"2.0","id":"status-probe","method":"nacho/status","params":{}}"#;
pub(super) const WAIT: Duration = Duration::from_secs(5);

pub(super) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn request(method: &str, path: &str, auth: (&HeaderName, &str)) -> Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, TEST_HOST)
        .header(auth.0, auth.1)
}

pub(super) async fn verify_stock_browser_asset_is_public(router: &Router) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/web/app.js")
                .header(header::HOST, TEST_HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/javascript; charset=utf-8"
    );
    assert!(
        !response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .is_empty()
    );
}

#[tokio::test]
async fn owner_browser_and_static_bearer_only_get_the_browser_http_surface() {
    let relay = FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let host = boot_linked_host(&relay, &tmp).await;
    let router = build_connect_router(&host);
    let browser = TestBrowserKey::from_seed([24; 32]);
    let (_, cookie) = run_mint_and_exchange(&router, &relay, &browser).await;
    let bearer = format!("Bearer {TEST_STATIC_TOKEN}");

    for (identity, auth) in [
        ("linked browser", (&header::COOKIE, cookie.as_str())),
        ("static bearer", (&header::AUTHORIZATION, bearer.as_str())),
    ] {
        let (status, _, snapshot) = send(
            &router,
            request("GET", "/ui", auth).body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{identity}: {snapshot}");
        assert!(
            snapshot["root"].is_object(),
            "not a UI snapshot: {snapshot}"
        );

        let (status, _, routes) = send(
            &router,
            request("GET", "/api/connect/routes", auth)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{identity}: {routes}");
        assert_eq!(routes["machine"], TEST_MACHINE_ID);
        assert_eq!(routes["current"], TEST_ORIGIN);
        assert!(routes["routes"].is_array());
        assert_eq!(routes["expires"].is_i64(), auth.0 == header::COOKIE);

        verify_non_browser_routes_absent(&router, identity, auth).await;
        upload_read_and_open_preview(&router, auth).await;
    }

    host.shutdown().await;
}

async fn verify_non_browser_routes_absent(
    router: &Router,
    identity: &str,
    auth: (&HeaderName, &str),
) {
    for (method, path) in [
        ("GET", "/status"),
        ("POST", "/rpc"),
        ("GET", "/sessions/test/status"),
        ("POST", "/sessions/test/turn"),
        ("POST", "/sessions/test/turn/stream"),
        ("POST", "/sessions/test/resume"),
        ("GET", "/sessions/test/events"),
        ("GET", "/sessions/test/workspace"),
        ("POST", "/sessions/test/workspace"),
        ("POST", "/sessions/test/service/service.connect/status"),
        ("POST", "/owner/service/service.connect/status"),
        ("GET", "/owner/app"),
        ("GET", "/owner/app.sha256"),
    ] {
        let body = if path == "/rpc" { STATUS_RPC } else { "{}" };
        let (status, _, _) = send(
            router,
            request(method, path, auth)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{identity} {method} {path}");
    }
}

async fn upload_read_and_open_preview(router: &Router, auth: (&HeaderName, &str)) {
    let (status, _, attachment) = send(
        router,
        request("POST", "/files", auth)
            .header("x-file-name", "example.txt")
            .header("x-scope-id", "connect-test-room")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from("abcdef"))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "upload: {attachment}");
    assert_eq!(attachment["name"], "example.txt");
    let path = format!("/files/{}", attachment["id"].as_str().unwrap());

    verify_full_and_ranged_read(router, &path, auth).await;

    let (status, _, action) = send(
        router,
        request("POST", "/ui/action", auth)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "surface_id": "nacho.media-viewer.overlay",
                    "plugin_id": "nacho.media-viewer",
                    "service": services::MEDIA_VIEWER,
                    "action_id": "open",
                    "payload": { "items": [{ "file": attachment, "url": path }], "initial": 0 }
                })
                .to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "preview action: {action}");
    assert_eq!(action["ok"], true, "{action}");
    assert_eq!(action["data"], json!({ "open": true }));
}

async fn verify_full_and_ranged_read(router: &Router, path: &str, auth: (&HeaderName, &str)) {
    for (range, expected_status, expected_body) in [
        (None, StatusCode::OK, "abcdef"),
        (Some("bytes=1-3"), StatusCode::PARTIAL_CONTENT, "bcd"),
    ] {
        let mut req = request("GET", path, auth);
        if let Some(range) = range {
            req = req.header(header::RANGE, range);
        }
        let res = router
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), expected_status, "read {path} {range:?}");
        assert_eq!(res.headers()[header::CONTENT_TYPE], "text/plain");
        if range.is_some() {
            assert_eq!(res.headers()[header::CONTENT_RANGE], "bytes 1-3/6");
        }
        let body = res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(body.as_ref(), expected_body.as_bytes());
    }
}

#[tokio::test]
async fn connect_socket_requires_an_admitted_ticket_and_only_sends_invalidations() {
    let relay = FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let host = boot_linked_host(&relay, &tmp).await;
    let router = build_connect_router(&host);
    let browser = TestBrowserKey::from_seed([25; 32]);
    let (_, cookie) = run_mint_and_exchange(&router, &relay, &browser).await;
    let ticket = issue_ticket(&router, TEST_HOST, (&header::COOKIE, &cookie)).await;
    let (ws, server) = serve_socket(router).await;
    let mut socket = verify_socket_admission(&ws, &ticket, &cookie).await;
    verify_socket_ignores_rpc(&mut socket).await;
    verify_socket_invalidations(&host.kernel, &mut socket).await;

    socket.close(None).await.unwrap();
    server.abort();
    host.shutdown().await;
}

pub(super) async fn issue_ticket(router: &Router, host: &str, auth: (&HeaderName, &str)) -> String {
    let (status, headers, ticket) = send(
        router,
        Request::post("/auth/ws-ticket")
            .header(header::HOST, host)
            .header(auth.0, auth.1)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ticket}");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(ticket["expires_in"], 30);
    ticket["ticket"].as_str().unwrap().to_owned()
}

pub(super) async fn serve_socket(router: Router) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws = format!("ws://{}/ws", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (ws, server)
}

async fn verify_socket_admission(ws: &str, ticket: &str, cookie: &str) -> Socket {
    let bearer = format!("Bearer {TEST_STATIC_TOKEN}");
    for (query, auth) in [
        ("", None),
        ("", Some((&header::COOKIE, cookie))),
        ("", Some((&header::AUTHORIZATION, bearer.as_str()))),
        ("?ticket=not-issued", None),
        (
            "?ticket=not-issued",
            Some((&header::AUTHORIZATION, "Bearer fake")),
        ),
        (
            "?ticket=not-issued",
            Some((&header::AUTHORIZATION, bearer.as_str())),
        ),
    ] {
        assert_rejected(&format!("{ws}{query}"), auth).await;
    }

    let socket = open_socket(ws, ticket).await;
    assert_rejected(&format!("{ws}?ticket={ticket}"), None).await;
    socket
}

pub(super) async fn open_socket(ws: &str, ticket: &str) -> Socket {
    let ticket_url = format!("{ws}?ticket={ticket}");
    let (socket, upgrade) = timeout(WAIT, connect_async(ws_request(&ticket_url, None)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(upgrade.status(), StatusCode::SWITCHING_PROTOCOLS);
    socket
}

async fn verify_socket_ignores_rpc(socket: &mut Socket) {
    socket.send(Message::Text(STATUS_RPC.into())).await.unwrap();
    verify_socket_responds(socket, b"after status request").await;
}

pub(super) async fn verify_socket_responds(socket: &mut Socket, marker: &'static [u8]) {
    socket.send(Message::Ping(marker.into())).await.unwrap();
    timeout(WAIT, async {
        loop {
            match socket.next().await.unwrap().unwrap() {
                Message::Pong(bytes) if bytes.as_ref() == marker => break,
                Message::Text(text) => {
                    assert_invalidation(text.as_str());
                }
                other => panic!("unexpected frame before Pong: {other:?}"),
            }
        }
    })
    .await
    .expect("socket did not respond to Ping");
}

async fn verify_socket_invalidations(kernel: &nacho_kernel::Kernel, socket: &mut Socket) {
    for (source, outbound) in [
        (topics::UI_UPDATED, topics::UI_UPDATED),
        (TOPIC_ROUTES_UPDATED, TOPIC_ROUTES_UPDATED),
        (topics::AGENT_TOOL_RESULT, topics::UI_UPDATED),
        (topics::SESSION_EVENT, topics::UI_UPDATED),
    ] {
        kernel
            .emit(
                source,
                Payload::json(&json!({ "session_id": "test", "detail": "not for the wire" }))
                    .unwrap(),
            )
            .await
            .unwrap();
        timeout(WAIT, async {
            loop {
                let frame = socket.next().await.unwrap().unwrap();
                let Message::Text(text) = frame else {
                    panic!("unexpected frame while waiting for {outbound}: {frame:?}");
                };
                let msg = assert_invalidation(text.as_str());
                if msg["params"]["topic"] == outbound {
                    break;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {outbound} invalidation for {source}"));
    }
}

fn ws_request(
    url: &str,
    auth: Option<(&HeaderName, &str)>,
) -> tokio_tungstenite::tungstenite::handshake::client::Request {
    let mut req = url.into_client_request().unwrap();
    req.headers_mut()
        .insert(header::HOST, TEST_HOST.parse().unwrap());
    req.headers_mut()
        .insert(header::ORIGIN, TEST_ORIGIN.parse().unwrap());
    if let Some((name, value)) = auth {
        req.headers_mut()
            .insert(name.clone(), value.parse().unwrap());
    }
    req
}

pub(super) async fn assert_rejected(url: &str, auth: Option<(&HeaderName, &str)>) {
    let result = timeout(WAIT, connect_async(ws_request(url, auth)))
        .await
        .unwrap();
    assert!(
        matches!(result, Err(Error::Http(ref res)) if res.status() == StatusCode::UNAUTHORIZED),
        "expected a rejected upgrade, got {result:?}"
    );
}

fn assert_invalidation(text: &str) -> Value {
    let msg: Value = serde_json::from_str(text).unwrap();
    let topic = msg["params"]["topic"].as_str().unwrap_or_default();
    assert!(
        matches!(topic, topics::UI_UPDATED | TOPIC_ROUTES_UPDATED),
        "expected only invalidations, got {msg}"
    );
    assert_eq!(
        msg,
        json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "topic": topic } })
    );
    msg
}
