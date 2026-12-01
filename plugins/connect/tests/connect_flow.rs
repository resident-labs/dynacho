#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ed25519_dalek::{Signature, Verifier as _, VerifyingKey};
use tempfile::TempDir;

use common::{
    FakeHost, FakeRelay, FakeTunnelRunner, GrantMode, MintClaimArgs, TEST_MACHINE_ID, TEST_ORIGIN,
    TEST_TS_ORIGIN, TestBrowserKey, make_mint_claims, make_revoke_claims,
};
use dyna_connect_plugin::crypto::{
    b64url_decode, device_verification_code, hello_message, mint_message,
};
use dyna_connect_plugin::files::ConnectFiles;
use dyna_connect_plugin::operations::{LinkOperations, PollOutcome, poll_once};
use dyna_connect_plugin::relay::RelayClient;
use dyna_connect_plugin::sessions::SessionManager;
use dyna_connect_plugin::{
    ApproveDeviceReq, AuthCredentials, AuthOutcome, ConnectSession, ExchangeOutcome, ExchangeReq,
    ExchangeRes, HandoffReq, ReportedEndpoint, RevokeDeviceReq, SetSettingsReq, StartLinkReq,
    TunnelContext, TunnelSupervisor,
};

struct TestHarness {
    _tmp: TempDir,
    relay: FakeRelay,
    host: Arc<FakeHost>,
    files: Arc<ConnectFiles>,
    runner: Arc<FakeTunnelRunner>,
    tunnel: Arc<TunnelSupervisor>,
    ops: LinkOperations,
    sessions: SessionManager,
    routes: Arc<Mutex<Vec<ReportedEndpoint>>>,
}

impl TestHarness {
    async fn new(has_cloudflared: bool) -> Self {
        let tmp = TempDir::new().unwrap();
        let relay = FakeRelay::start().await;
        let host = Arc::new(FakeHost::new(1_700_000_000));
        let files = Arc::new(ConnectFiles::open(tmp.path()).unwrap());
        let runner = Arc::new(FakeTunnelRunner::new(has_cloudflared));
        let routes = Arc::new(Mutex::new(vec![ReportedEndpoint {
            kind: "tailnet".to_owned(),
            http_base_url: TEST_TS_ORIGIN.to_owned(),
            network: Some("tailscale".to_owned()),
        }]));
        let tunnel = Arc::new(TunnelSupervisor::start(TunnelContext {
            files: Arc::clone(&files),
            host: Arc::clone(&host) as Arc<dyn dyna_connect_plugin::Host>,
            runner: Arc::clone(&runner) as Arc<dyn dyna_connect_plugin::TunnelRunner>,
            app_port: 7430,
            enabled: true,
            routes: Arc::clone(&routes),
            backoff_base_ms: 20,
        }));
        let ops = LinkOperations::new(
            Arc::clone(&files),
            7430,
            Some(50),
            Arc::clone(&tunnel),
            Arc::clone(&routes),
        );
        let sessions = SessionManager::new(
            Arc::clone(&files),
            Some("static-dev-token".to_owned()),
            Arc::clone(&routes),
        );
        Self {
            _tmp: tmp,
            relay,
            host,
            files,
            runner,
            tunnel,
            ops,
            sessions,
            routes,
        }
    }

    async fn link_now(&self) {
        self.ops
            .start_link(
                Arc::clone(&self.host) as Arc<dyn dyna_connect_plugin::Host>,
                StartLinkReq {
                    relay: Some(self.relay.base_url.clone()),
                    name: Some("hermeslab-demo".to_owned()),
                    app_port: Some(7430),
                },
            )
            .await
            .unwrap();
        self.ops.stop();
        self.relay.approve_link();
        let snapshot = self.routes.lock().unwrap().clone();
        let outcome = poll_once(self.host.as_ref(), &self.files, &snapshot, 7430)
            .await
            .unwrap();
        assert_eq!(outcome, PollOutcome::Linked);
        self.tunnel.wake();
    }

    async fn mint_code(&self, browser: &TestBrowserKey, origin: &str, nonce: &str) -> String {
        let now = self.host.now();
        let claims = make_mint_claims(
            &self.relay,
            MintClaimArgs {
                origin,
                jkt: &browser.jkt,
                dev: "dev_phone_1",
                epoch: 1,
                nonce,
                now,
            },
        );
        let jws = self.relay.sign_relay_jws(&claims);
        let minted = self
            .sessions
            .mint(self.host.as_ref(), TEST_ORIGIN, &jws)
            .await
            .unwrap();
        verify_mint_sig(&self.files, nonce, &minted.code, &minted.sig);
        minted.code
    }

    async fn exchange_code(
        &self,
        browser: &TestBrowserKey,
        origin: &str,
        code: String,
        jti: &str,
    ) -> ExchangeOutcome {
        let proof = browser.proof("POST", &format!("{origin}/api/connect/session"), self.host.now(), jti);
        self.sessions
            .exchange(
                self.host.as_ref(),
                origin,
                ExchangeReq {
                    code: Some(code),
                    handoff: None,
                    proof,
                    device_label: None,
                },
            )
            .await
            .unwrap()
    }

    async fn issue_session(
        &self,
        browser: &TestBrowserKey,
        origin: &str,
        nonce: &str,
        jti: &str,
    ) -> (ExchangeRes, ConnectSession) {
        let code = self.mint_code(browser, origin, nonce).await;
        let ExchangeOutcome::Issued(issued) = self.exchange_code(browser, origin, code, jti).await
        else {
            panic!("expected issued session");
        };
        let AuthOutcome::Session(sess) = self.auth_cookie(origin, &issued.access_token).await
        else {
            panic!("expected cookie auth to succeed");
        };
        (issued, *sess)
    }

    async fn auth_cookie(&self, origin: &str, token: &str) -> AuthOutcome {
        self.sessions
            .authenticate(
                self.host.as_ref(),
                AuthCredentials {
                    method: "GET".to_owned(),
                    url: format!("{origin}/status"),
                    origin: origin.to_owned(),
                    cookie: Some(token.to_owned()),
                    ..AuthCredentials::default()
                },
            )
            .await
            .unwrap()
    }
}

fn verify_mint_sig(files: &ConnectFiles, nonce: &str, code: &str, sig_b64: &str) {
    let key = files.load_existing_key().unwrap();
    let sig_bytes = b64url_decode(sig_b64).unwrap();
    let sig = Signature::from_slice(&sig_bytes).unwrap();
    let msg = mint_message(nonce, code);
    key.verifying_key().verify(msg.as_bytes(), &sig).unwrap();
}

#[tokio::test]
async fn full_link_poll_tunnel_jwks_status_unlink_flow() {
    let h = TestHarness::new(true).await;
    let started = h
        .ops
        .start_link(
            Arc::clone(&h.host) as Arc<dyn dyna_connect_plugin::Host>,
            StartLinkReq {
                relay: Some(h.relay.base_url.clone()),
                name: Some("hermeslab-demo".to_owned()),
                app_port: Some(7430),
            },
        )
        .await
        .unwrap();
    assert_eq!(started.user_code, "ABCD-1234");
    h.relay.approve_link();
    tokio::time::timeout(Duration::from_secs(3), h.runner.started_notify.notified())
        .await
        .unwrap();
    let status = h.ops.status(h.host.as_ref()).await.unwrap();
    assert!(status.linked && !status.connector_missing);
    assert!(h.files.has_tunnel_token() && h.files.load_jwks(h.host.now()).is_ok());
    assert!(h.runner.starts.load(Ordering::SeqCst) >= 1);

    let key = h.files.load_existing_key().unwrap();
    let client = RelayClient::new(&h.relay.base_url, key).unwrap();
    let info = client.machine_status(TEST_MACHINE_ID, h.host.now()).await.unwrap();
    assert_eq!(info.id, TEST_MACHINE_ID);
    assert!(info.cards.is_none());
    {
        let rs = h.relay.state.lock().unwrap();
        assert!(rs.legacy_card_fields.is_empty());
        assert!(rs.reported_app_ports.contains(&7430));
    }
    h.ops.unlink(h.host.as_ref()).await.unwrap();
    assert!(!h.ops.status(h.host.as_ref()).await.unwrap().linked);
    assert!(!h.files.has_tunnel_token() && h.relay.state.lock().unwrap().unlinked);
}

#[tokio::test]
async fn hello_signature_verification() {
    let h = TestHarness::new(false).await;
    h.link_now().await;
    let nonce = "0123456789abcdef_hello";
    let res = h.sessions.hello(h.host.as_ref(), TEST_ORIGIN, nonce).await.unwrap();
    assert_eq!(res.machine, TEST_MACHINE_ID);
    let pk_bytes: [u8; 32] = b64url_decode(&res.key).unwrap().try_into().unwrap();
    let vk = VerifyingKey::from_bytes(&pk_bytes).unwrap();
    let sig = Signature::from_slice(&b64url_decode(&res.sig).unwrap()).unwrap();
    vk.verify(hello_message(&res.machine, &res.origin, &res.nonce).as_bytes(), &sig)
        .unwrap();
    let bad = h.sessions.hello(h.host.as_ref(), TEST_ORIGIN, "short").await;
    assert_eq!(bad.unwrap_err().status_code(), 400);
}

#[tokio::test]
async fn mint_exchange_and_authenticate_dpop_cookie_funnel() {
    let h = TestHarness::new(false).await;
    h.link_now().await;
    let browser = TestBrowserKey::from_seed([11u8; 32]);
    let (issued, _) = h
        .issue_session(&browser, TEST_ORIGIN, "nonce_mint_000001", "jti_exch_00000001")
        .await;
    let proof = browser.dpop_proof(
        "GET",
        &format!("{TEST_ORIGIN}/status"),
        h.host.now(),
        (&issued.access_token, "jti_auth_00000001"),
    );
    let dpop_res = h
        .sessions
        .authenticate(
            h.host.as_ref(),
            AuthCredentials {
                method: "GET".to_owned(),
                url: format!("{TEST_ORIGIN}/status"),
                origin: TEST_ORIGIN.to_owned(),
                authorization: Some(format!("DPoP {}", issued.access_token)),
                dpop: Some(proof),
                ..AuthCredentials::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(dpop_res, AuthOutcome::Session(_)));
    let funnel = h
        .sessions
        .authenticate(
            h.host.as_ref(),
            AuthCredentials {
                tailscale_funnel: true,
                ..AuthCredentials::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(funnel, AuthOutcome::Forbidden(_)));
}

#[tokio::test]
async fn renew_grant_cache_and_token_overlap() {
    let h = TestHarness::new(false).await;
    h.link_now().await;
    let browser = TestBrowserKey::from_seed([12u8; 32]);
    let (issued, sess) = h
        .issue_session(&browser, TEST_ORIGIN, "nonce_mint_000002", "jti_exch_00000002")
        .await;
    h.host.advance(10);
    let p1 = browser.proof("POST", &format!("{TEST_ORIGIN}/api/connect/renew"), h.host.now(), "jti_renew_0000001");
    let r1 = h.sessions.renew(h.host.as_ref(), TEST_ORIGIN, &sess, &p1).await.unwrap();
    assert!(!r1.grace && h.relay.grant_calls() == 1);

    h.host.advance(10);
    let AuthOutcome::Session(sess_2) = h.auth_cookie(TEST_ORIGIN, &issued.access_token).await
    else {
        panic!("old token should stay valid during 30s overlap");
    };
    let p2 = browser.proof("POST", &format!("{TEST_ORIGIN}/api/connect/renew"), h.host.now(), "jti_renew_0000002");
    let r2 = h.sessions.renew(h.host.as_ref(), TEST_ORIGIN, &sess_2, &p2).await.unwrap();
    assert_eq!(h.relay.grant_calls(), 1);

    h.host.advance(35);
    assert_eq!(h.auth_cookie(TEST_ORIGIN, &issued.access_token).await, AuthOutcome::Ended);
    assert!(matches!(h.auth_cookie(TEST_ORIGIN, &r2.access_token).await, AuthOutcome::Session(_)));
}

#[tokio::test]
async fn renew_offline_grace_relay_refusal_and_30d_end() {
    let h = TestHarness::new(false).await;
    h.link_now().await;
    let browser = TestBrowserKey::from_seed([13u8; 32]);
    let (_, sess) = h
        .issue_session(&browser, TEST_ORIGIN, "nonce_mint_000003", "jti_exch_00000003")
        .await;
    h.relay.set_grant_mode(GrantMode::HttpStatus(503));
    h.host.advance(70);
    let p1 = browser.proof("POST", &format!("{TEST_ORIGIN}/api/connect/renew"), h.host.now(), "jti_renew_0000011");
    let grace = h.sessions.renew(h.host.as_ref(), TEST_ORIGIN, &sess, &p1).await.unwrap();
    assert!(grace.grace);

    h.host.advance(1_000);
    let p2 = browser.proof("POST", &format!("{TEST_ORIGIN}/api/connect/renew"), h.host.now(), "jti_renew_0000012");
    assert_eq!(
        h.sessions.renew(h.host.as_ref(), TEST_ORIGIN, &sess, &p2).await.unwrap_err().status_code(),
        503
    );

    h.relay.set_grant_mode(GrantMode::HttpStatus(403));
    let p3 = browser.proof("POST", &format!("{TEST_ORIGIN}/api/connect/renew"), h.host.now(), "jti_renew_0000013");
    assert_eq!(
        h.sessions.renew(h.host.as_ref(), TEST_ORIGIN, &sess, &p3).await.unwrap_err().status_code(),
        401
    );

    h.relay.set_grant_mode(GrantMode::Active { epoch: 1 });
    let (issued_2, _) = h
        .issue_session(&browser, TEST_ORIGIN, "nonce_mint_000004", "jti_exch_00000004")
        .await;
    h.host.advance(30 * 24 * 3600 + 10);
    assert_eq!(h.auth_cookie(TEST_ORIGIN, &issued_2.access_token).await, AuthOutcome::Ended);
}

#[tokio::test]
async fn push_revoke_and_epoch_bump() {
    let h = TestHarness::new(false).await;
    h.link_now().await;
    let browser = TestBrowserKey::from_seed([22u8; 32]);
    let (issued, _) = h
        .issue_session(&browser, TEST_ORIGIN, "nonce_mint_000010", "jti_exch_00000010")
        .await;
    let revoke_claims = make_revoke_claims(&h.relay, "dev_phone_1", 2, "nonce_revoke_0001", h.host.now());
    let res = h
        .sessions
        .revoke(h.host.as_ref(), &h.relay.sign_relay_jws(&revoke_claims))
        .await
        .unwrap();
    assert!(res.ok);
    assert_eq!(h.auth_cookie(TEST_ORIGIN, &issued.access_token).await, AuthOutcome::Ended);
    let link = dyna_connect_plugin::store::get_link(h.host.as_ref()).await.unwrap().unwrap();
    assert_eq!(link.epoch, 2);
}

#[tokio::test]
async fn handoff_code_flow() {
    let h = TestHarness::new(false).await;
    h.link_now().await;
    let browser_1 = TestBrowserKey::from_seed([33u8; 32]);
    let browser_2 = TestBrowserKey::from_seed([44u8; 32]);
    let (_, sess) = h
        .issue_session(&browser_1, TEST_ORIGIN, "nonce_mint_000020", "jti_exch_00000020")
        .await;
    let handoff_proof = browser_1.proof(
        "POST",
        &format!("{TEST_ORIGIN}/api/connect/handoff"),
        h.host.now(),
        "jti_handoff_00001",
    );
    let handoff = h
        .sessions
        .handoff(
            h.host.as_ref(),
            TEST_ORIGIN,
            &sess,
            HandoffReq {
                target: TEST_TS_ORIGIN.to_owned(),
                proof: handoff_proof,
            },
        )
        .await
        .unwrap();
    let target_proof = browser_2.proof(
        "POST",
        &format!("{TEST_TS_ORIGIN}/api/connect/session"),
        h.host.now(),
        "jti_handoff_00002",
    );
    let ExchangeOutcome::Issued(switched) = h
        .sessions
        .exchange(
            h.host.as_ref(),
            TEST_TS_ORIGIN,
            ExchangeReq {
                code: None,
                handoff: Some(handoff.code),
                proof: target_proof,
                device_label: None,
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected issued handoff session");
    };
    assert!(matches!(
        h.auth_cookie(TEST_TS_ORIGIN, &switched.access_token).await,
        AuthOutcome::Session(_)
    ));
}

#[tokio::test]
async fn device_approval_flow() {
    let h = TestHarness::new(false).await;
    h.link_now().await;
    let device_a = TestBrowserKey::from_seed([55u8; 32]);
    let device_b = TestBrowserKey::from_seed([66u8; 32]);
    let _ = h.issue_session(&device_a, TEST_ORIGIN, "nonce_dev_a_00001", "jti_dev_a_0000001").await;
    h.sessions
        .set_settings(
            h.host.as_ref(),
            SetSettingsReq {
                require_device_approval: Some(true),
                ..SetSettingsReq::default()
            },
        )
        .await
        .unwrap();
    let _ = h.issue_session(&device_a, TEST_ORIGIN, "nonce_dev_a_00002", "jti_dev_a_0000002").await;

    let code_b = h.mint_code(&device_b, TEST_ORIGIN, "nonce_dev_b_00001").await;
    let ExchangeOutcome::ApprovalPending(pending) = h
        .exchange_code(&device_b, TEST_ORIGIN, code_b.clone(), "jti_dev_b_0000001")
        .await
    else {
        panic!("expected approval_pending for untrusted device B");
    };
    assert_eq!(pending.error, "approval_pending");
    assert_eq!(pending.verification_code, device_verification_code(&device_b.jkt));
    assert_eq!(h.sessions.list_devices(h.host.as_ref()).await.unwrap().pending.len(), 1);

    let approve_req = ApproveDeviceReq {
        jkt: device_b.jkt.clone(),
        label: Some("Aria's iPhone".to_owned()),
    };
    h.sessions.approve_device(h.host.as_ref(), approve_req).await.unwrap();
    let ExchangeOutcome::Issued(issued_b) = h
        .exchange_code(&device_b, TEST_ORIGIN, code_b, "jti_dev_b_0000002")
        .await
    else {
        panic!("expected approved device B to exchange same unspent code");
    };
    let revoke_req = RevokeDeviceReq { jkt: device_b.jkt.clone() };
    h.sessions.revoke_device(h.host.as_ref(), revoke_req).await.unwrap();
    assert_eq!(h.auth_cookie(TEST_ORIGIN, &issued_b.access_token).await, AuthOutcome::Ended);
}
