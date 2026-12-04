use std::sync::Mutex;
use std::time::Duration;

use dyna_connect::store::{NS_CONNECT, PREFIX_SESSIONS, put_session, session_key};
use dyna_connect::{AuthCredentials, AuthOutcome, Host, HostError, HostFuture};
use nacho_contracts::{services, storage::KvListRes};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::time::timeout;

use super::{TEST_ORIGIN, TestBrowserKey, TestHarness};

struct ReadGate {
    captured: oneshot::Sender<Value>,
    release: oneshot::Receiver<()>,
}

struct SessionReadPause<'a> {
    host: &'a dyn Host,
    gate: Mutex<Option<ReadGate>>,
}

impl Host for SessionReadPause<'_> {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            let is_session_listing = service == services::STORAGE
                && method == "kv_list"
                && input["namespace"] == NS_CONNECT
                && input["prefix"] == PREFIX_SESSIONS;
            let result = self.host.call(service, method, input).await?;
            if is_session_listing {
                let gate = self.gate.lock().unwrap().take();
                if let Some(gate) = gate {
                    gate.captured.send(result.clone()).unwrap();
                    gate.release.await.unwrap();
                }
            }
            Ok(result)
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        self.host.emit(topic, data)
    }

    fn now_secs(&self) -> i64 {
        self.host.now_secs()
    }
}

#[tokio::test]
async fn revoking_after_session_row_read_still_denies_admission() {
    let h = TestHarness::new(false).await;
    h.link_now().await;
    let browser = TestBrowserKey::from_seed([32; 32]);
    let (issued, session) = h
        .issue_session(
            &browser,
            TEST_ORIGIN,
            "nonce_mint_row_read",
            "jti_exchange_row_read",
        )
        .await;
    let (captured, read) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    let paused = SessionReadPause {
        host: h.host.as_ref(),
        gate: Mutex::new(Some(ReadGate { captured, release })),
    };
    let auth = h.sessions.authenticate(
        &paused,
        AuthCredentials {
            method: "GET".to_owned(),
            url: format!("{TEST_ORIGIN}/ui"),
            origin: TEST_ORIGIN.to_owned(),
            cookie: Some(issued.access_token),
            ..AuthCredentials::default()
        },
    );
    let revoke = async {
        let snapshot: KvListRes = serde_json::from_value(read.await.unwrap()).unwrap();
        let key = session_key(&session.id);
        assert!(snapshot.entries.iter().any(|entry| entry.key == key));
        h.sessions
            .revoke_session(h.host.as_ref(), &session.id)
            .await
            .unwrap();
        put_session(h.host.as_ref(), &session).await.unwrap();
        resume.send(()).unwrap();
    };
    let (outcome, ()) = timeout(Duration::from_secs(5), async { tokio::join!(auth, revoke) })
        .await
        .expect("session snapshot or revoke did not complete");
    assert_eq!(outcome.unwrap(), AuthOutcome::Ended);
}
