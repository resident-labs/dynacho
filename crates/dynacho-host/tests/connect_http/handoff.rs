use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use dyna_connect::store::{NS_CONNECT, device_key};
use dynacho_host::{build_connect_router, build_router};
use nacho_contracts::{services, storage::KvDeleteReq};
use nacho_kernel::Payload;
use serde_json::{Value, json};

use super::allowlist::serve_socket;
use super::renewal::cookie_status;
use super::revocation::{Admission, edit_session_row, target_session_id};
use super::{
    FakeRelay, TEST_HOST, TEST_TS_HOST, TestBrowserKey, boot_linked_host, issued_credentials,
    mint_claims, now_secs, owner_connect_call, run_exchange, run_mint_and_exchange,
    run_mint_claims, send, send_renewal,
};

async fn send_handoff(
    router: &Router,
    browser: &TestBrowserKey,
    (source, target): (&str, &str),
    token: &str,
    jti: &str,
) -> (StatusCode, Value) {
    let proof = browser.proof(
        "POST",
        &format!("https://{source}/api/connect/handoff"),
        jti,
        Some(token),
    );
    let (status, _, body) = send(
        router,
        Request::post("/api/connect/handoff")
            .header(header::HOST, source)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header("dpop", proof)
            .body(Body::from(
                json!({ "target": format!("https://{target}") }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    (status, body)
}

pub(super) async fn issue_handoff(
    router: &Router,
    browser: &TestBrowserKey,
    routes: (&str, &str),
    token: &str,
    jti: &str,
) -> String {
    let (status, body) = send_handoff(router, browser, routes, token, jti).await;
    assert_eq!(status, StatusCode::OK, "handoff failed: {body}");
    let code = body["code"].as_str().unwrap();
    assert!(!code.is_empty());
    code.to_owned()
}

async fn redeem_handoff(
    router: &Router,
    browser: &TestBrowserKey,
    target: &str,
    code: &str,
    jti: &str,
) -> (StatusCode, HeaderMap, Value) {
    let proof = browser.proof(
        "POST",
        &format!("https://{target}/api/connect/session"),
        jti,
        None,
    );
    send(
        router,
        Request::post("/api/connect/session")
            .header(header::HOST, target)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "handoff": code, "proof": proof }).to_string(),
            ))
            .unwrap(),
    )
    .await
}

async fn move_session(
    router: &Router,
    (source, token): (&TestBrowserKey, &str),
    destination: &TestBrowserKey,
    routes: (&str, &str),
) -> (String, String) {
    let code = issue_handoff(
        router,
        source,
        routes,
        token,
        &format!("move_{}", source.jkt),
    )
    .await;
    let (status, headers, body) = redeem_handoff(
        router,
        destination,
        routes.1,
        &code,
        &format!("arrive_{}", destination.jkt),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "handoff exchange failed: {body}");
    issued_credentials(&headers, &body)
}

async fn assert_handoff_rejected(
    router: &Router,
    browser: &TestBrowserKey,
    target: &str,
    code: &str,
    jti: &str,
) {
    let (status, headers, body) = redeem_handoff(router, browser, target, code, jti).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "handoff exchange: {body}");
    assert_eq!(body["error"], "invalid_handoff", "handoff exchange: {body}");
    assert!(!headers.contains_key(header::SET_COOKIE));
    assert!(body["access_token"].is_null());
}

#[tokio::test]
async fn owner_device_revoke_ends_existing_handoffs_but_not_a_separate_trusted_key() {
    let relay = FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let host = boot_linked_host(&relay, &tmp).await;
    let router = build_connect_router(&host);
    let owner = build_router(&host, None);
    let (ws, server) = serve_socket(router.clone()).await;
    let a = TestBrowserKey::from_seed([41; 32]);
    let b = TestBrowserKey::from_seed([42; 32]);
    let c = TestBrowserKey::from_seed([43; 32]);
    let independent = TestBrowserKey::from_seed([44; 32]);

    let (token_a, cookie_a) = run_mint_and_exchange(&router, &relay, &a).await;
    let (token_b, cookie_b) =
        move_session(&router, (&a, &token_a), &b, (TEST_HOST, TEST_TS_HOST)).await;
    let (_, cookie_c) = move_session(&router, (&b, &token_b), &c, (TEST_TS_HOST, TEST_HOST)).await;
    let mut claims = mint_claims(&relay, &independent.jkt);
    claims.dev = mint_claims(&relay, &a.jkt).dev;
    let code = run_mint_claims(&router, &relay, &claims).await;
    let (_, independent_cookie) = run_exchange(&router, &independent, &code).await;

    let mut lineage = Vec::new();
    for (address, cookie) in [
        (TEST_HOST, cookie_a),
        (TEST_TS_HOST, cookie_b),
        (TEST_HOST, cookie_c),
    ] {
        lineage.push(Admission::establish(&router, &ws, address, (&header::COOKIE, &cookie)).await);
    }
    let mut survivor = Admission::establish(
        &router,
        &ws,
        TEST_HOST,
        (&header::COOKIE, &independent_cookie),
    )
    .await;
    assert_eq!(
        owner_connect_call(&owner, "revoke_device", json!({ "jkt": a.jkt })).await,
        json!({ "ok": true })
    );
    for connection in &mut lineage {
        connection.assert_ended(&ws).await;
    }
    survivor.assert_survives(&ws).await;
    server.abort();
    host.shutdown().await;
}

#[tokio::test]
async fn saved_descendant_handoffs_fail_after_revoke_and_reapproval() {
    let relay = FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let host = boot_linked_host(&relay, &tmp).await;
    let router = build_connect_router(&host);
    let owner = build_router(&host, None);
    let a = TestBrowserKey::from_seed([45; 32]);
    let b = TestBrowserKey::from_seed([46; 32]);
    let c = TestBrowserKey::from_seed([47; 32]);
    let (token_a, _) = run_mint_and_exchange(&router, &relay, &a).await;
    let (token_b, _) = move_session(&router, (&a, &token_a), &b, (TEST_HOST, TEST_TS_HOST)).await;
    let routes = (TEST_TS_HOST, TEST_HOST);
    let before_approval =
        issue_handoff(&router, &b, routes, &token_b, "save_before_approval").await;
    let after_approval = issue_handoff(&router, &b, routes, &token_b, "save_after_approval").await;
    assert_ne!(before_approval, after_approval);

    assert_eq!(
        owner_connect_call(&owner, "revoke_device", json!({ "jkt": a.jkt })).await,
        json!({ "ok": true })
    );
    assert_handoff_rejected(
        &router,
        &c,
        TEST_HOST,
        &before_approval,
        "try_before_approval",
    )
    .await;
    let approved = owner_connect_call(&owner, "approve_device", json!({ "jkt": a.jkt })).await;
    assert_eq!(approved["jkt"], a.jkt);
    assert_handoff_rejected(
        &router,
        &c,
        TEST_HOST,
        &after_approval,
        "try_after_approval",
    )
    .await;
    host.shutdown().await;
}

#[tokio::test]
async fn legacy_session_authenticates_and_renews_but_cannot_handoff() {
    let relay = FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let host = boot_linked_host(&relay, &tmp).await;
    let router = build_connect_router(&host);
    let owner = build_router(&host, None);
    let browser = TestBrowserKey::from_seed([48; 32]);
    let (token, cookie) = run_mint_and_exchange(&router, &relay, &browser).await;
    let id = target_session_id(&owner, &browser).await;
    edit_session_row(&host.kernel, &id, |row| {
        row.as_object_mut().unwrap().remove("trusted_jkt");
    })
    .await;

    assert_eq!(cookie_status(&router, &cookie).await, StatusCode::OK);
    let (status, headers, body) = send_renewal(&router, &browser, &token).await;
    assert_eq!(status, StatusCode::OK, "legacy renewal failed: {body}");
    let (rotated, rotated_cookie) = issued_credentials(&headers, &body);
    assert_ne!(rotated, token);
    let (status, body) = send_handoff(
        &router,
        &browser,
        (TEST_HOST, TEST_TS_HOST),
        &rotated,
        "request_legacy_handoff",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "legacy handoff: {body}");
    assert_eq!(
        body,
        json!({
            "error": "sign_in_again",
            "message": "This sign-in cannot move to another address. Open /connect and sign in again on this device, then retry."
        })
    );
    assert_eq!(
        cookie_status(&router, &rotated_cookie).await,
        StatusCode::OK
    );
    host.shutdown().await;
}

#[tokio::test]
async fn live_trust_is_needed_for_both_handoff_issue_and_redemption() {
    let relay = FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let host = boot_linked_host(&relay, &tmp).await;
    let router = build_connect_router(&host);
    let source = TestBrowserKey::from_seed([49; 32]);
    let destination = TestBrowserKey::from_seed([50; 32]);
    let (token, cookie) = run_mint_and_exchange(&router, &relay, &source).await;
    let routes = (TEST_HOST, TEST_TS_HOST);
    let code = issue_handoff(&router, &source, routes, &token, "issue_with_trust").await;
    let delete = KvDeleteReq {
        namespace: NS_CONNECT.to_owned(),
        key: device_key(&source.jkt),
    };
    host.kernel
        .call_service(
            services::STORAGE,
            "kv_delete",
            Payload::json(&delete).unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(cookie_status(&router, &cookie).await, StatusCode::OK);
    let (status, body) =
        send_handoff(&router, &source, routes, &token, "issue_without_trust").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "handoff without trust: {body}"
    );
    assert_eq!(
        body["error"], "invalid_handoff",
        "handoff without trust: {body}"
    );
    assert!(body["code"].is_null());
    assert_handoff_rejected(
        &router,
        &destination,
        TEST_TS_HOST,
        &code,
        "redeem_without_trust",
    )
    .await;
    host.shutdown().await;
}

#[tokio::test]
async fn handoff_redemption_reads_the_current_source_session() {
    let relay = FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let host = boot_linked_host(&relay, &tmp).await;
    let router = build_connect_router(&host);
    let owner = build_router(&host, None);
    let source = TestBrowserKey::from_seed([51; 32]);
    let destination = TestBrowserKey::from_seed([52; 32]);
    let (token, _) = run_mint_and_exchange(&router, &relay, &source).await;
    let code = issue_handoff(
        &router,
        &source,
        (TEST_HOST, TEST_TS_HOST),
        &token,
        "before_source_expiry",
    )
    .await;
    let id = target_session_id(&owner, &source).await;
    edit_session_row(&host.kernel, &id, |row| row["end"] = json!(now_secs() - 1)).await;

    assert_handoff_rejected(
        &router,
        &destination,
        TEST_TS_HOST,
        &code,
        "after_source_expiry",
    )
    .await;
    host.shutdown().await;
}
