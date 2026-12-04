use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use dynacho_host::{build_connect_router, build_router};
use serde_json::{Value, json};
use tokio::time::timeout;

use super::{
    FakeRelay, TEST_HOST, TEST_ORIGIN, TestBrowserKey, boot_linked_host, owner_connect_call,
    owner_connect_sessions, run_mint_and_exchange, send, send_renewal,
};

const WAIT: Duration = Duration::from_secs(5);

async fn assert_owner_session_revoked(router: &Router, id: &str) {
    for session in owner_connect_sessions(router).await {
        assert_eq!(session["id"], id, "unexpected session: {session}");
        assert_eq!(session["revoked"], true, "revocation lost: {session}");
    }
}

async fn cookie_status(router: &Router, cookie: &str) -> StatusCode {
    let (status, _, _) = send(
        router,
        Request::get("/ui")
            .header(header::HOST, TEST_HOST)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    status
}

async fn assert_renewal_cannot_authenticate(
    router: &Router,
    browser: &TestBrowserKey,
    response: (StatusCode, HeaderMap, Value),
    original_token: &str,
) {
    let (status, headers, body) = response;
    match status {
        StatusCode::OK => {
            let rotated_token = body["access_token"].as_str().unwrap();
            assert_ne!(rotated_token, original_token);
            if let Some(cookie) = headers.get(header::SET_COOKIE) {
                let cookie_pair = cookie.to_str().unwrap().split(';').next().unwrap();
                assert_eq!(
                    cookie_status(router, cookie_pair).await,
                    StatusCode::UNAUTHORIZED
                );
            }

            let proof = browser.proof(
                "GET",
                &format!("{TEST_ORIGIN}/ui"),
                "jti_after_racing_renewal",
                Some(rotated_token),
            );
            let (status, _, _) = send(
                router,
                Request::get("/ui")
                    .header(header::HOST, TEST_HOST)
                    .header(header::AUTHORIZATION, format!("DPoP {rotated_token}"))
                    .header("dpop", proof)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        StatusCode::UNAUTHORIZED => {
            assert!(!headers.contains_key(header::SET_COOKIE));
            assert!(body["access_token"].is_null());
        }
        _ => panic!("unexpected renewal response {status}: {body}"),
    }
}

#[tokio::test]
async fn owner_revoke_outlasts_an_already_admitted_renewal() {
    let relay = FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let host = boot_linked_host(&relay, &tmp).await;
    let router = build_connect_router(&host);
    let owner = build_router(&host, None);
    let browser = TestBrowserKey::from_seed([31; 32]);
    let (token, cookie) = run_mint_and_exchange(&router, &relay, &browser).await;
    assert_eq!(cookie_status(&router, &cookie).await, StatusCode::OK);
    let sessions = owner_connect_sessions(&owner).await;
    assert_eq!(sessions.len(), 1);
    let id = sessions[0]["id"].as_str().unwrap();

    let (grant_entered, resume_grant) = relay.pause_next_grant();
    let revoke = async {
        grant_entered
            .await
            .expect("renewal did not reach the relay");
        let response =
            owner_connect_call(&owner, "revoke_session", json!({ "session_id": id })).await;
        assert_eq!(response, json!({ "ok": true }));
        assert_owner_session_revoked(&owner, id).await;
        assert_eq!(
            cookie_status(&router, &cookie).await,
            StatusCode::UNAUTHORIZED
        );
        resume_grant
            .send(())
            .expect("relay dropped blocked renewal");
    };
    let (response, ()) = timeout(WAIT, async {
        tokio::join!(send_renewal(&router, &browser, &token), revoke)
    })
    .await
    .expect("renewal and owner revoke did not finish");

    assert_renewal_cannot_authenticate(&router, &browser, response, &token).await;
    assert_owner_session_revoked(&owner, id).await;
    assert_eq!(
        cookie_status(&router, &cookie).await,
        StatusCode::UNAUTHORIZED
    );
    host.shutdown().await;
}
