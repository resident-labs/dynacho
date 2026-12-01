#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use dyna_connect_plugin::crypto::{
    KeySet, OkpJwk, RelayClaims, b64url_decode, b64url_encode, fingerprint, public_key_b64url,
    sha256_b64url, sign_ed25519_b64url,
};
use dyna_connect_plugin::{LinkAttemptState, MachineInfo, Owner, ReportedEndpoint};
use dynacho_host::{
    DynachoHost, HostFileConfig, PluginsConfig, ResolvedConfig, ServeArgs, build_connect_router,
    build_router,
};
use ed25519_dalek::{SigningKey, VerifyingKey};
use http_body_util::BodyExt;
use nacho_kernel::Payload;
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{Signature as P256Sig, SigningKey as P256SigningKey, VerifyingKey as P256Vk};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tower::ServiceExt;

const TEST_HOST: &str = "m-mach_1.residentlabs.dev";
const TEST_ORIGIN: &str = "https://m-mach_1.residentlabs.dev";
const TEST_TS_ORIGIN: &str = "https://box.tail.ts.net";
const TEST_OWNER_ID: &str = "usr_1";
const TEST_MACHINE_ID: &str = "mach_1";

struct TestBrowserKey {
    signing: P256SigningKey,
    x: String,
    y: String,
    jkt: String,
}

impl TestBrowserKey {
    fn from_seed(seed: [u8; 32]) -> Self {
        let signing = P256SigningKey::from_slice(&seed).unwrap();
        let vk = P256Vk::from(&signing);
        let point = vk.to_encoded_point(false);
        let x = b64url_encode(&point.x().unwrap()[..]);
        let y = b64url_encode(&point.y().unwrap()[..]);
        let canonical = format!(r#"{{"crv":"P-256","kty":"EC","x":"{x}","y":"{y}"}}"#);
        let jkt = sha256_b64url(canonical.as_bytes());
        Self { signing, x, y, jkt }
    }

    fn proof(&self, htm: &str, htu: &str, jti: &str, access_token: Option<&str>) -> String {
        let header = json!({
            "alg": "ES256",
            "typ": "dpop+jwt",
            "jwk": { "kty": "EC", "crv": "P-256", "x": self.x, "y": self.y }
        });
        let mut claims = json!({
            "htm": htm,
            "htu": htu,
            "iat": now_secs(),
            "jti": jti
        });
        if let Some(tok) = access_token {
            claims["ath"] = Value::String(sha256_b64url(tok.as_bytes()));
        }
        let p0 = b64url_encode(&serde_json::to_vec(&header).unwrap());
        let p1 = b64url_encode(&serde_json::to_vec(&claims).unwrap());
        let signing_input = format!("{p0}.{p1}");
        let sig: P256Sig = self.signing.sign(signing_input.as_bytes());
        format!("{signing_input}.{}", b64url_encode(&sig.to_bytes()))
    }
}

struct FakeRelayState {
    base_url: String,
    signing_key: SigningKey,
    kid: String,
    machine_pubkey: Option<String>,
}

struct FakeRelay {
    base_url: String,
    state: Arc<Mutex<FakeRelayState>>,
    handle: JoinHandle<()>,
}

impl FakeRelay {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let state = Arc::new(Mutex::new(FakeRelayState {
            base_url: base_url.clone(),
            signing_key: SigningKey::from_bytes(&[7u8; 32]),
            kid: "relay-k1".to_owned(),
            machine_pubkey: None,
        }));
        let app = Router::new()
            .route("/v1/link/start", post(relay_link_start))
            .route("/v1/link/poll", post(relay_link_poll))
            .route("/v1/machine/tunnel-token", post(relay_tunnel_token))
            .route("/v1/machine/grant", post(relay_grant))
            .route("/v1/machine/routes", post(relay_ok))
            .route("/v1/machine/origin", post(relay_ok))
            .route("/.well-known/jwks.json", get(relay_jwks))
            .with_state(Arc::clone(&state));
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base_url,
            state,
            handle,
        }
    }

    fn sign_relay_jws(&self, claims: &RelayClaims) -> String {
        let guard = self.state.lock().unwrap();
        let header = json!({
            "alg": "EdDSA",
            "kid": guard.kid,
            "typ": "dyna-connect+jws"
        });
        let p0 = b64url_encode(&serde_json::to_vec(&header).unwrap());
        let p1 = b64url_encode(&serde_json::to_vec(claims).unwrap());
        let signing_input = format!("{p0}.{p1}");
        let sig = sign_ed25519_b64url(&guard.signing_key, signing_input.as_bytes());
        format!("{signing_input}.{sig}")
    }
}

impl Drop for FakeRelay {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn relay_link_start(
    State(state): State<Arc<Mutex<FakeRelayState>>>,
    body: String,
) -> Json<Value> {
    let parsed: Value = serde_json::from_str(&body).unwrap();
    let pubkey = parsed["pubkey"].as_str().unwrap();
    let mut guard = state.lock().unwrap();
    guard.machine_pubkey = Some(pubkey.to_owned());
    let pk_raw: [u8; 32] = b64url_decode(pubkey).unwrap().try_into().unwrap();
    let fp = fingerprint(&VerifyingKey::from_bytes(&pk_raw).unwrap());
    let base = guard.base_url.clone();
    Json(json!({
        "id": "lnk_http_1",
        "userCode": "ABCD-1234",
        "url": format!("{base}/link?code=ABCD-1234"),
        "fingerprint": fp,
        "expires": 2_000_000_000_000_i64
    }))
}

async fn relay_link_poll(State(state): State<Arc<Mutex<FakeRelayState>>>) -> Json<Value> {
    let guard = state.lock().unwrap();
    let info = MachineInfo {
        id: TEST_MACHINE_ID.to_owned(),
        name: "test-box".to_owned(),
        owner: Owner {
            id: TEST_OWNER_ID.to_owned(),
            name: "Aria".to_owned(),
        },
        epoch: 1,
        status: "linked".to_owned(),
        app: TEST_ORIGIN.to_owned(),
        cards: None,
        relay: guard.base_url.clone(),
    };
    Json(json!({ "status": "linked", "machine": info }))
}

async fn relay_tunnel_token() -> Json<Value> {
    Json(json!({ "token": "fake-cf-tunnel-token-xyz" }))
}

async fn relay_grant() -> Json<Value> {
    Json(json!({ "active": true, "epoch": 1 }))
}

async fn relay_ok() -> Json<Value> {
    Json(json!({ "ok": true }))
}

async fn relay_jwks(State(state): State<Arc<Mutex<FakeRelayState>>>) -> Json<KeySet> {
    let guard = state.lock().unwrap();
    Json(KeySet {
        keys: vec![OkpJwk {
            kty: "OKP".to_owned(),
            crv: "Ed25519".to_owned(),
            x: public_key_b64url(&guard.signing_key),
            kid: guard.kid.clone(),
            alg: Some("EdDSA".to_owned()),
            key_use: Some("sig".to_owned()),
        }],
    })
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

async fn send(router: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

async fn boot_linked_host(relay: &FakeRelay, tmp: &tempfile::TempDir) -> DynachoHost {
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
    plugins.connect.data_dir = Some(tmp.path().to_string_lossy().into_owned());
    plugins.connect.app_port = 7420;
    plugins.connect.no_tunnel = true;
    plugins.connect.poll_interval_ms = Some(20);
    plugins.connect.routes = vec![ReportedEndpoint {
        kind: "tailscale".to_owned(),
        http_base_url: TEST_TS_ORIGIN.to_owned(),
        network: None,
    }];
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let start_payload = Payload::json(&json!({
        "relay": relay.base_url,
        "name": "test-box",
        "app_port": 7420
    }))
    .unwrap();
    host.kernel
        .call_service("service.connect", "start_link", start_payload)
        .await
        .unwrap();
    for _ in 0..100 {
        if let Ok(status) = host.connect.status().await
            && status.linked
            && status.attempt_state == LinkAttemptState::Linked
        {
            return host;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("host did not become linked against fake relay");
}

fn mint_claims(relay: &FakeRelay, jkt: &str, nonce: &str) -> RelayClaims {
    let now = now_secs();
    RelayClaims {
        op: "mint".to_owned(),
        iss: relay.base_url.clone(),
        aud: TEST_MACHINE_ID.to_owned(),
        sub: TEST_OWNER_ID.to_owned(),
        dev: "dev_1".to_owned(),
        origin: TEST_ORIGIN.to_owned(),
        jkt: jkt.to_owned(),
        epoch: 1,
        nonce: nonce.to_owned(),
        iat: now,
        exp: now + 30,
    }
}

async fn run_mint_and_exchange(
    router: &Router,
    relay: &FakeRelay,
    browser: &TestBrowserKey,
) -> (String, String) {
    let code = run_mint(router, relay, browser).await;
    run_exchange(router, browser, &code).await
}

async fn run_mint(router: &Router, relay: &FakeRelay, browser: &TestBrowserKey) -> String {
    let jws = relay.sign_relay_jws(&mint_claims(relay, &browser.jkt, "mint_nonce_12345678"));
    let (wrong_status, _, _) = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/connect/v1/mint")
            .header(header::HOST, "127.0.0.1:7420")
            .body(Body::from(jws.clone()))
            .unwrap(),
    )
    .await;
    assert_eq!(wrong_status, StatusCode::NOT_FOUND);

    let (mint_status, _, mint_body) = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/connect/v1/mint")
            .header(header::HOST, TEST_HOST)
            .body(Body::from(jws))
            .unwrap(),
    )
    .await;
    assert_eq!(mint_status, StatusCode::OK, "mint failed: {mint_body}");
    mint_body["code"].as_str().unwrap().to_owned()
}

async fn run_exchange(router: &Router, browser: &TestBrowserKey, code: &str) -> (String, String) {
    let proof = browser.proof(
        "POST",
        &format!("{TEST_ORIGIN}/api/connect/session"),
        "jti_exchange_123456",
        None,
    );
    let (ex_status, ex_headers, ex_body) = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/api/connect/session")
            .header(header::HOST, TEST_HOST)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "code": code, "proof": proof }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(ex_status, StatusCode::OK, "exchange failed: {ex_body}");
    let cookie_hdr = ex_headers
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(cookie_hdr.starts_with("__Host-dyna_connect="));
    assert!(cookie_hdr.contains("HttpOnly"));
    assert!(cookie_hdr.contains("Secure"));
    let access_token = ex_body["access_token"].as_str().unwrap().to_owned();
    let cookie_pair = cookie_hdr.split(';').next().unwrap().to_owned();
    (access_token, cookie_pair)
}

async fn verify_cookie_and_ws_ticket(router: &Router, cookie_pair: &str) {
    let (st_status, _, _) = send(
        router,
        Request::builder()
            .method("GET")
            .uri("/status")
            .header(header::HOST, TEST_HOST)
            .header(header::COOKIE, cookie_pair)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_status, StatusCode::OK);

    let (tk_status, _, tk_body) = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/auth/ws-ticket")
            .header(header::HOST, TEST_HOST)
            .header(header::COOKIE, cookie_pair)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(tk_status, StatusCode::OK);
    let ticket = tk_body["ticket"].as_str().unwrap();

    let (ws_status, _, _) = send(
        router,
        Request::builder()
            .method("GET")
            .uri(format!("/ws?ticket={ticket}"))
            .header(header::HOST, TEST_HOST)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_ne!(ws_status, StatusCode::UNAUTHORIZED);

    let (reuse_status, _, _) = send(
        router,
        Request::builder()
            .method("GET")
            .uri(format!("/ws?ticket={ticket}"))
            .header(header::HOST, TEST_HOST)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reuse_status, StatusCode::UNAUTHORIZED);
}

async fn verify_dpop_status_and_routes(
    router: &Router,
    browser: &TestBrowserKey,
    access_token: &str,
) {
    let st_proof = browser.proof(
        "GET",
        &format!("{TEST_ORIGIN}/status"),
        "jti_status_12345678",
        Some(access_token),
    );
    let (st_status, _, _) = send(
        router,
        Request::builder()
            .method("GET")
            .uri("/status")
            .header(header::HOST, TEST_HOST)
            .header(header::AUTHORIZATION, format!("DPoP {access_token}"))
            .header("dpop", st_proof)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(st_status, StatusCode::OK);

    let rt_proof = browser.proof(
        "GET",
        &format!("{TEST_ORIGIN}/api/connect/routes"),
        "jti_routes_12345678",
        Some(access_token),
    );
    let (rt_status, rt_headers, rt_body) = send(
        router,
        Request::builder()
            .method("GET")
            .uri("/api/connect/routes")
            .header(header::HOST, TEST_HOST)
            .header(header::ORIGIN, TEST_TS_ORIGIN)
            .header(header::AUTHORIZATION, format!("DPoP {access_token}"))
            .header("dpop", rt_proof)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(rt_status, StatusCode::OK, "routes failed: {rt_body}");
    assert_eq!(
        rt_headers
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some(TEST_TS_ORIGIN)
    );
}

async fn verify_dpop_renew_and_handoff(
    router: &Router,
    browser: &TestBrowserKey,
    access_token: &str,
) -> String {
    let renew_proof = browser.proof(
        "POST",
        &format!("{TEST_ORIGIN}/api/connect/renew"),
        "jti_renew_123456789",
        None,
    );
    let (rn_status, rn_headers, rn_body) = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/api/connect/renew")
            .header(header::HOST, TEST_HOST)
            .header(header::AUTHORIZATION, format!("DPoP {access_token}"))
            .header("dpop", renew_proof)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(rn_status, StatusCode::OK, "renew failed: {rn_body}");
    assert!(rn_headers.contains_key(header::SET_COOKIE));
    let new_token = rn_body["access_token"].as_str().unwrap().to_owned();
    assert_ne!(new_token, access_token);

    let ho_proof = browser.proof(
        "POST",
        &format!("{TEST_ORIGIN}/api/connect/handoff"),
        "jti_handoff_1234567",
        Some(&new_token),
    );
    let (ho_status, _, ho_body) = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/api/connect/handoff")
            .header(header::HOST, TEST_HOST)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("DPoP {new_token}"))
            .header("dpop", ho_proof)
            .body(Body::from(json!({ "target": TEST_TS_ORIGIN }).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(ho_status, StatusCode::OK, "handoff failed: {ho_body}");
    assert!(!ho_body["code"].as_str().unwrap().is_empty());
    new_token
}

async fn verify_dpop_logout(router: &Router, browser: &TestBrowserKey, token: &str) {
    let lo_proof = browser.proof(
        "POST",
        &format!("{TEST_ORIGIN}/api/connect/logout"),
        "jti_logout_12345678",
        Some(token),
    );
    let (lo_status, lo_headers, lo_body) = send(
        router,
        Request::builder()
            .method("POST")
            .uri("/api/connect/logout")
            .header(header::HOST, TEST_HOST)
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header("dpop", lo_proof)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(lo_status, StatusCode::OK, "logout failed: {lo_body}");
    assert_eq!(lo_body["ok"], Value::Bool(true));
    let cleared: Vec<&str> = lo_headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    assert!(cleared.iter().any(|c| c.starts_with("__Host-dyna_connect=;")));
    assert!(cleared.iter().any(|c| c.starts_with("dyna_connect=;")));

    let after_proof = browser.proof(
        "GET",
        &format!("{TEST_ORIGIN}/status"),
        "jti_after_logout_12",
        Some(token),
    );
    let (after_status, _, _) = send(
        router,
        Request::builder()
            .method("GET")
            .uri("/status")
            .header(header::HOST, TEST_HOST)
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header("dpop", after_proof)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(after_status, StatusCode::UNAUTHORIZED);
}

async fn verify_cors_preflight(router: &Router) {
    let (ok_opt_status, ok_opt_headers, _) = send(
        router,
        Request::builder()
            .method("OPTIONS")
            .uri("/api/connect/routes")
            .header(header::HOST, TEST_HOST)
            .header(header::ORIGIN, TEST_ORIGIN)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(ok_opt_status, StatusCode::NO_CONTENT);
    assert_eq!(
        ok_opt_headers
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some(TEST_ORIGIN)
    );

    let (bad_opt_status, bad_opt_headers, _) = send(
        router,
        Request::builder()
            .method("OPTIONS")
            .uri("/api/connect/routes")
            .header(header::HOST, TEST_HOST)
            .header(header::ORIGIN, "https://evil.example")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(bad_opt_status, StatusCode::NO_CONTENT);
    assert!(
        !bad_opt_headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN),
        "evil origin must not receive ACAO"
    );
}

async fn verify_owner_routes_absent_on_connect(router: &Router) {
    for (method, path) in [
        ("POST", "/owner/service/service.connect/status"),
        ("GET", "/owner/app"),
        ("GET", "/owner/app.sha256"),
    ] {
        let (status, _, _) = send(
            router,
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, TEST_HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
    }
}

async fn verify_unauthenticated_connect_routes(router: &Router) {
    for (method, path) in [
        ("GET", "/status"),
        ("GET", "/ui"),
        ("POST", "/rpc"),
        ("GET", "/ws"),
        ("POST", "/auth/ws-ticket"),
    ] {
        let (status, _, _) = send(
            router,
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, TEST_HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }

    let (funnel_status, _, funnel_body) = send(
        router,
        Request::builder()
            .method("GET")
            .uri("/status")
            .header(header::HOST, TEST_HOST)
            .header("tailscale-funnel-request", "1")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(funnel_status, StatusCode::FORBIDDEN);
    assert_eq!(funnel_body["error"], json!("funnel_blocked"));
}

async fn verify_linked_hello(router: &Router) {
    let (hello_status, hello_headers, hello_body) = send(
        router,
        Request::builder()
            .method("GET")
            .uri("/connect/v1/hello?nonce=hello_nonce_123456")
            .header(header::HOST, TEST_HOST)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(hello_status, StatusCode::OK);
    assert_eq!(
        hello_headers
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );
    assert_eq!(hello_body["machine"], json!(TEST_MACHINE_ID));
    assert_eq!(hello_body["origin"], json!(TEST_ORIGIN));
}

async fn verify_main_loopback_unauthenticated_works(main_router: &Router, expect_linked: bool) {
    for path in ["/status", "/ui"] {
        let (status, _, _) = send(
            main_router,
            Request::builder()
                .method("GET")
                .uri(path)
                .header(header::HOST, "127.0.0.1:7420")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "GET {path}");
    }
    let (owner_status, _, owner_body) = send(
        main_router,
        Request::builder()
            .method("POST")
            .uri("/owner/service/service.connect/status")
            .header(header::HOST, "127.0.0.1:7420")
            .body(Body::from("{}"))
            .unwrap(),
    )
    .await;
    assert_eq!(owner_status, StatusCode::OK);
    assert_eq!(owner_body["linked"], Value::Bool(expect_linked));
}

#[tokio::test]
async fn unlinked_connect_router_enforces_auth_and_main_router_allows_loopback() {
    let mut plugins = PluginsConfig::default();
    plugins.link.bind_addr = Some("127.0.0.1:0".to_owned());
    let host = DynachoHost::boot_in_memory(&plugins, false).await.unwrap();
    let main_router = build_router(&host, None);
    let connect_router = build_connect_router(&host);

    verify_main_loopback_unauthenticated_works(&main_router, false).await;
    verify_unauthenticated_connect_routes(&connect_router).await;
    verify_owner_routes_absent_on_connect(&connect_router).await;

    let (hello_status, _, _) = send(
        &connect_router,
        Request::builder()
            .method("GET")
            .uri("/connect/v1/hello?nonce=0123456789abcdef")
            .header(header::HOST, "127.0.0.1:7421")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(hello_status, StatusCode::NOT_FOUND);

    let err = host
        .kernel
        .call_service("service.connect", "start_link", Payload::json(&json!({})).unwrap())
        .await;
    assert!(err.is_err(), "start_link without connect_port must fail");

    host.shutdown().await;
}

#[tokio::test]
async fn linked_connect_router_runs_full_flow_while_main_router_stays_local() {
    let relay = FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let host = boot_linked_host(&relay, &tmp).await;
    let main_router = build_router(&host, None);
    let connect_router = build_connect_router(&host);

    verify_main_loopback_unauthenticated_works(&main_router, true).await;
    verify_unauthenticated_connect_routes(&connect_router).await;
    verify_owner_routes_absent_on_connect(&connect_router).await;
    verify_linked_hello(&connect_router).await;

    let browser = TestBrowserKey::from_seed([9u8; 32]);
    let (access_token, cookie_pair) =
        run_mint_and_exchange(&connect_router, &relay, &browser).await;

    verify_cookie_and_ws_ticket(&connect_router, &cookie_pair).await;
    verify_dpop_status_and_routes(&connect_router, &browser, &access_token).await;
    let new_token = verify_dpop_renew_and_handoff(&connect_router, &browser, &access_token).await;
    verify_dpop_logout(&connect_router, &browser, &new_token).await;
    verify_cors_preflight(&connect_router).await;

    host.shutdown().await;
}

#[test]
fn connect_port_and_no_tunnel_config_resolve_explicitly() {
    let unset = ResolvedConfig::resolve(
        &ServeArgs::default(),
        HostFileConfig::default(),
        None,
    )
    .unwrap();
    assert_eq!(unset.connect_port, None);
    assert_eq!(unset.plugins.connect.app_port, 0);

    let from_toml = HostFileConfig::from_toml_str("[host]\nconnect_port = 7421\n").unwrap();
    let resolved_toml =
        ResolvedConfig::resolve(&ServeArgs::default(), from_toml.clone(), None).unwrap();
    assert_eq!(resolved_toml.connect_port, Some(7421));
    assert_eq!(resolved_toml.plugins.connect.app_port, 7421);

    let args = ServeArgs::parse(&[
        "--port".to_owned(),
        "7430".to_owned(),
        "--connect-port".to_owned(),
        "7431".to_owned(),
        "--no-tunnel".to_owned(),
    ])
    .unwrap();
    assert!(args.no_tunnel);
    let resolved =
        ResolvedConfig::resolve(&args, from_toml, Some("tok-123".to_owned())).unwrap();
    assert_eq!(resolved.connect_port, Some(7431));
    assert!(resolved.plugins.connect.no_tunnel);
    assert_eq!(resolved.plugins.connect.app_port, 7431);
    assert_eq!(
        resolved.plugins.connect.static_token.as_deref(),
        Some("tok-123")
    );
    assert!(resolved.plugins.connect.data_dir.is_some());
}

#[tokio::test]
async fn session_exchange_names_device_from_user_agent() {
    let relay = FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let host = boot_linked_host(&relay, &tmp).await;
    let connect_router = build_connect_router(&host);
    let browser = TestBrowserKey::from_seed([14u8; 32]);
    let code = run_mint(&connect_router, &relay, &browser).await;
    let proof = browser.proof(
        "POST",
        &format!("{TEST_ORIGIN}/api/connect/session"),
        "jti_ua_exchange_1234",
        None,
    );
    let ua = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_4 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Mobile/15E148 Safari/604.1";
    let (status, _, body) = send(
        &connect_router,
        Request::builder()
            .method("POST")
            .uri("/api/connect/session")
            .header(header::HOST, TEST_HOST)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::USER_AGENT, ua)
            .body(Body::from(
                json!({ "code": code, "proof": proof }).to_string(),
            ))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "exchange failed: {body}");

    let devices: Value = host
        .kernel
        .call_service("service.connect", "list_devices", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(devices["trusted"][0]["label"], "Safari on iPhone");

    let sessions: Value = host
        .kernel
        .call_service("service.connect", "list_sessions", Payload::empty())
        .await
        .unwrap()
        .parse_json()
        .unwrap();
    assert_eq!(sessions["sessions"][0]["device"], "Safari on iPhone");

    host.shutdown().await;
}

#[tokio::test]
async fn connect_router_ws_ticket_rejects_bogus_forged_and_replayed_and_allows_valid() {
    let relay = FakeRelay::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let host = boot_linked_host(&relay, &tmp).await;
    let router = build_connect_router(&host);

    let (bogus_status, _, _) = send(
        &router,
        Request::builder()
            .method("GET")
            .uri("/ws?ticket=bogus")
            .header(header::HOST, TEST_HOST)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(bogus_status, StatusCode::UNAUTHORIZED);

    let (forged_status, _, _) = send(
        &router,
        Request::builder()
            .method("GET")
            .uri("/ws?ticket=bogus")
            .header(header::HOST, TEST_HOST)
            .header(header::AUTHORIZATION, "Bearer fake")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(forged_status, StatusCode::UNAUTHORIZED);

    let browser = TestBrowserKey::from_seed([21u8; 32]);
    let (_access_token, cookie_pair) = run_mint_and_exchange(&router, &relay, &browser).await;
    verify_cookie_and_ws_ticket(&router, &cookie_pair).await;

    host.shutdown().await;
}
