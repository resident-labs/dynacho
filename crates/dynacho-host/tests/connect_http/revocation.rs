use axum::Router;
use axum::body::Body;
use axum::http::{HeaderName, Request, StatusCode, header};
use dyna_connect::ListSessionsRes;
use dynacho_host::{build_connect_router, build_router};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Error, Message, error::ProtocolError};

use super::allowlist::{
    Socket, WAIT, assert_rejected, issue_ticket, open_socket, serve_socket, verify_socket_responds,
};
use super::{
    FakeRelay, TEST_STATIC_TOKEN, TestBrowserKey, boot_linked_host, run_mint_and_exchange, send,
};

enum Revoke {
    Session,
    Device,
}

struct Admission {
    outstanding: String,
    socket: Socket,
}

impl Admission {
    async fn establish(router: &Router, ws: &str, auth: (&HeaderName, &str)) -> Self {
        let outstanding = issue_ticket(router, auth).await;
        let live_ticket = issue_ticket(router, auth).await;
        let mut socket = open_socket(ws, &live_ticket).await;
        verify_socket_responds(&mut socket, b"before revoke").await;
        Self {
            outstanding,
            socket,
        }
    }

    async fn assert_revoked(&mut self, ws: &str) {
        timeout(WAIT, async {
            loop {
                match self.socket.next().await {
                    None
                    | Some(Ok(Message::Close(_)))
                    | Some(Err(
                        Error::ConnectionClosed
                        | Error::Protocol(ProtocolError::ResetWithoutClosingHandshake),
                    )) => break,
                    Some(Ok(Message::Text(_))) => {}
                    frame => panic!("expected revoked socket to close, received {frame:?}"),
                }
            }
        })
        .await
        .expect("revoked socket did not close without another client request");
        assert_rejected(&format!("{ws}?ticket={}", self.outstanding), None).await;
    }

    async fn assert_survives(&mut self, ws: &str) {
        verify_socket_responds(&mut self.socket, b"after revoke").await;
        let mut socket = open_socket(ws, &self.outstanding).await;
        verify_socket_responds(&mut socket, b"outstanding ticket still works").await;
        socket.close(None).await.unwrap();
        self.socket.close(None).await.unwrap();
    }
}

async fn owner_service(router: &Router, method: &str, body: Value) -> Value {
    let (status, _, response) = send(
        router,
        Request::post(format!("/owner/service/service.connect/{method}"))
            .header(header::HOST, "127.0.0.1:7420")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{method}: {response}");
    response
}

async fn owner_revoke(router: &Router, how: Revoke, browser: &TestBrowserKey) {
    let (method, body) = match how {
        Revoke::Session => {
            let listed = owner_service(router, "list_sessions", json!({})).await;
            let listed: ListSessionsRes = serde_json::from_value(listed).unwrap();
            let session = listed
                .sessions
                .iter()
                .find(|session| session.jkt == browser.jkt)
                .unwrap();
            ("revoke_session", json!({ "session_id": session.id }))
        }
        Revoke::Device => ("revoke_device", json!({ "jkt": browser.jkt })),
    };
    assert_eq!(
        owner_service(router, method, body).await,
        json!({ "ok": true })
    );
}

async fn verify_revocation(how: Revoke) {
    let relay = FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let host = boot_linked_host(&relay, &tmp).await;
    let router = build_connect_router(&host);
    let owner_router = build_router(&host, None);
    let (ws, server) = serve_socket(router.clone()).await;
    let target = TestBrowserKey::from_seed([26; 32]);
    let survivor = TestBrowserKey::from_seed([27; 32]);
    let (_, target_cookie) = run_mint_and_exchange(&router, &relay, &target).await;
    let (_, survivor_cookie) = run_mint_and_exchange(&router, &relay, &survivor).await;
    let bearer = format!("Bearer {TEST_STATIC_TOKEN}");
    let mut target_admission =
        Admission::establish(&router, &ws, (&header::COOKIE, &target_cookie)).await;
    let mut survivor_admission =
        Admission::establish(&router, &ws, (&header::COOKIE, &survivor_cookie)).await;
    let mut static_admission =
        Admission::establish(&router, &ws, (&header::AUTHORIZATION, &bearer)).await;

    owner_revoke(&owner_router, how, &target).await;
    target_admission.assert_revoked(&ws).await;
    survivor_admission.assert_survives(&ws).await;
    static_admission.assert_survives(&ws).await;

    server.abort();
    host.shutdown().await;
}

#[tokio::test]
async fn owner_session_revoke_removes_only_that_sessions_socket_admission() {
    verify_revocation(Revoke::Session).await;
}

#[tokio::test]
async fn owner_device_revoke_removes_its_sessions_socket_admission() {
    verify_revocation(Revoke::Device).await;
}
