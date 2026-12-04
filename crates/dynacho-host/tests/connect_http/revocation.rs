use axum::Router;
use axum::http::{HeaderName, header};
use dyna_connect::TOPIC_SWEEP;
use dyna_connect::store::{NS_CONNECT, session_key};
use dynacho_host::{build_connect_router, build_router};
use futures_util::StreamExt;
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use nacho_kernel::{Kernel, Payload};
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Error, Message, error::ProtocolError};

use super::allowlist::{
    Socket, WAIT, assert_rejected, issue_ticket, open_socket, serve_socket, verify_socket_responds,
};
use super::{
    FakeRelay, TEST_HOST, TEST_STATIC_TOKEN, TestBrowserKey, boot_linked_host, now_secs,
    owner_connect_call, owner_connect_sessions, run_mint_and_exchange,
};

enum AdmissionEnd {
    SessionRevoke,
    DeviceRevoke,
    Sweep,
}

pub(super) struct Admission {
    outstanding: String,
    socket: Socket,
}

impl Admission {
    pub(super) async fn establish(
        router: &Router,
        ws: &str,
        host: &str,
        auth: (&HeaderName, &str),
    ) -> Self {
        let outstanding = issue_ticket(router, host, auth).await;
        let live_ticket = issue_ticket(router, host, auth).await;
        let mut socket = open_socket(ws, &live_ticket).await;
        verify_socket_responds(&mut socket, b"before admission changes").await;
        Self {
            outstanding,
            socket,
        }
    }

    pub(super) async fn assert_ended(&mut self, ws: &str) {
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
                    frame => panic!("expected socket to close, received {frame:?}"),
                }
            }
        })
        .await
        .expect("socket did not close without another client request");
        assert_rejected(&format!("{ws}?ticket={}", self.outstanding), None).await;
    }

    pub(super) async fn assert_survives(&mut self, ws: &str) {
        verify_socket_responds(&mut self.socket, b"after admission changes").await;
        let mut socket = open_socket(ws, &self.outstanding).await;
        verify_socket_responds(&mut socket, b"outstanding ticket still works").await;
        socket.close(None).await.unwrap();
        self.socket.close(None).await.unwrap();
    }
}

pub(super) async fn target_session_id(router: &Router, browser: &TestBrowserKey) -> String {
    let listed = owner_connect_sessions(router).await;
    let session = listed
        .iter()
        .find(|session| session["jkt"] == browser.jkt)
        .unwrap();
    session["id"].as_str().unwrap().to_owned()
}

pub(super) async fn edit_session_row(kernel: &Kernel, id: &str, edit: impl FnOnce(&mut Value)) {
    let key = session_key(id);
    let get = KvGetReq {
        namespace: NS_CONNECT.to_owned(),
        key: key.clone(),
    };
    let row: KvGetRes = kernel
        .call_service(services::STORAGE, "kv_get", Payload::json(&get).unwrap())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    let mut session = row.value.unwrap();
    edit(&mut session);
    let put = KvPutReq {
        namespace: NS_CONNECT.to_owned(),
        key,
        value: session,
    };
    kernel
        .call_service(services::STORAGE, "kv_put", Payload::json(&put).unwrap())
        .await
        .unwrap();
}

async fn expire_and_sweep(kernel: &Kernel, id: &str) {
    edit_session_row(kernel, id, |row| row["end"] = json!(now_secs() - 1)).await;
    kernel
        .emit(TOPIC_SWEEP, Payload::json(&json!({})).unwrap())
        .await
        .unwrap();
}

async fn end_admission(
    kernel: &Kernel,
    router: &Router,
    how: AdmissionEnd,
    browser: &TestBrowserKey,
) {
    let (method, body) = match how {
        AdmissionEnd::SessionRevoke => (
            "revoke_session",
            json!({ "session_id": target_session_id(router, browser).await }),
        ),
        AdmissionEnd::DeviceRevoke => ("revoke_device", json!({ "jkt": browser.jkt })),
        AdmissionEnd::Sweep => {
            let id = target_session_id(router, browser).await;
            expire_and_sweep(kernel, &id).await;
            return;
        }
    };
    assert_eq!(
        owner_connect_call(router, method, body).await,
        json!({ "ok": true })
    );
}

async fn verify_admission_ends(how: AdmissionEnd) {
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
        Admission::establish(&router, &ws, TEST_HOST, (&header::COOKIE, &target_cookie)).await;
    let mut survivor_admission =
        Admission::establish(&router, &ws, TEST_HOST, (&header::COOKIE, &survivor_cookie)).await;
    let mut static_admission =
        Admission::establish(&router, &ws, TEST_HOST, (&header::AUTHORIZATION, &bearer)).await;

    end_admission(&host.kernel, &owner_router, how, &target).await;
    target_admission.assert_ended(&ws).await;
    survivor_admission.assert_survives(&ws).await;
    static_admission.assert_survives(&ws).await;

    server.abort();
    host.shutdown().await;
}

#[tokio::test]
async fn owner_session_revoke_removes_only_that_sessions_socket_admission() {
    verify_admission_ends(AdmissionEnd::SessionRevoke).await;
}

#[tokio::test]
async fn owner_device_revoke_removes_its_sessions_socket_admission() {
    verify_admission_ends(AdmissionEnd::DeviceRevoke).await;
}

#[tokio::test]
async fn sweep_closes_only_the_idle_socket_whose_session_expired() {
    verify_admission_ends(AdmissionEnd::Sweep).await;
}
