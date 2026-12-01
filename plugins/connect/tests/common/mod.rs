#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use ed25519_dalek::{Signature, SigningKey, Verifier as _, VerifyingKey};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{Signature as P256Sig, SigningKey as P256SigningKey, VerifyingKey as P256Vk};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use dyna_connect_plugin::crypto::{
    KeySet, OkpJwk, RelayClaims, b64url_decode, b64url_encode, fingerprint, public_key_b64url,
    sha256_b64url, sign_ed25519_b64url,
};
use dyna_connect_plugin::{Host, HostError, HostFuture, MachineInfo, Owner, TunnelRunner};

pub const TEST_ORIGIN: &str = "https://m-mach_1.residentlabs.dev";
pub const TEST_TS_ORIGIN: &str = "https://box.tail.ts.net";
pub const TEST_OWNER_ID: &str = "usr_1";
pub const TEST_MACHINE_ID: &str = "mach_1";

pub struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    emitted: Mutex<Vec<(String, Value)>>,
    now: Arc<AtomicI64>,
}

impl FakeHost {
    pub fn new(initial_now: i64) -> Self {
        Self {
            kv: Mutex::new(BTreeMap::new()),
            emitted: Mutex::new(Vec::new()),
            now: Arc::new(AtomicI64::new(initial_now)),
        }
    }

    pub fn emitted_events(&self) -> Vec<(String, Value)> {
        self.emitted.lock().unwrap().clone()
    }

    pub fn advance(&self, secs: i64) {
        self.now.fetch_add(secs, Ordering::SeqCst);
    }

    pub fn now(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => {
                let req: KvGetReq = serde_json::from_value(input)
                    .map_err(|e| HostError::new("decode", e.to_string()))?;
                let value = self
                    .kv
                    .lock()
                    .unwrap()
                    .get(&(req.namespace, req.key))
                    .cloned();
                Ok(serde_json::to_value(KvGetRes { value }).unwrap())
            }
            (services::STORAGE, "kv_list") => {
                let req: KvListReq = serde_json::from_value(input)
                    .map_err(|e| HostError::new("decode", e.to_string()))?;
                let entries = self
                    .kv
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((ns, k), _)| ns == &req.namespace && k.starts_with(&req.prefix))
                    .map(|((_, k), v)| KvEntry {
                        key: k.clone(),
                        value: v.clone(),
                    })
                    .collect();
                Ok(serde_json::to_value(KvListRes { entries }).unwrap())
            }
            (services::STORAGE, "kv_put") => {
                let req: KvPutReq = serde_json::from_value(input)
                    .map_err(|e| HostError::new("decode", e.to_string()))?;
                self.kv
                    .lock()
                    .unwrap()
                    .insert((req.namespace, req.key), req.value);
                Ok(json!({ "ok": true }))
            }
            (services::STORAGE, "kv_delete") => {
                let req: KvDeleteReq = serde_json::from_value(input)
                    .map_err(|e| HostError::new("decode", e.to_string()))?;
                self.kv.lock().unwrap().remove(&(req.namespace, req.key));
                Ok(json!({ "ok": true }))
            }
            (services::TIMER, _) => Ok(json!({ "ok": true })),
            _ => Err(HostError::new("unknown_service", service)),
        }
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let res = self.handle(service, method, input);
        Box::pin(async move { res })
    }

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<Value, HostError>> {
        self.emitted.lock().unwrap().push((topic.to_owned(), data));
        Box::pin(async move { Ok(json!({ "ok": true })) })
    }

    fn now_secs(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

pub struct FakeTunnelRunner {
    pub has_binary: AtomicBool,
    pub starts: AtomicUsize,
    pub started_notify: Notify,
}

impl FakeTunnelRunner {
    pub fn new(has_binary: bool) -> Self {
        Self {
            has_binary: AtomicBool::new(has_binary),
            starts: AtomicUsize::new(0),
            started_notify: Notify::new(),
        }
    }
}

impl TunnelRunner for FakeTunnelRunner {
    fn find_binary(&self) -> Option<PathBuf> {
        self.has_binary
            .load(Ordering::SeqCst)
            .then(|| PathBuf::from("/usr/bin/fake-cloudflared"))
    }

    fn run<'a>(
        &'a self,
        _binary: PathBuf,
        _token_file: PathBuf,
        mut shutdown: watch::Receiver<bool>,
    ) -> HostFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.starts.fetch_add(1, Ordering::SeqCst);
            self.started_notify.notify_waiters();
            let _ = shutdown.changed().await;
            Ok(())
        })
    }
}

pub struct TestBrowserKey {
    signing: P256SigningKey,
    x: String,
    y: String,
    pub jkt: String,
}

impl TestBrowserKey {
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let signing = P256SigningKey::from_slice(&seed).unwrap();
        let vk = P256Vk::from(&signing);
        let point = vk.to_encoded_point(false);
        let x = b64url_encode(&point.x().unwrap()[..]);
        let y = b64url_encode(&point.y().unwrap()[..]);
        let canonical = format!(r#"{{"crv":"P-256","kty":"EC","x":"{x}","y":"{y}"}}"#);
        let jkt = sha256_b64url(canonical.as_bytes());
        Self { signing, x, y, jkt }
    }

    pub fn proof(&self, htm: &str, htu: &str, iat: i64, jti: &str) -> String {
        self.sign_proof(htm, htu, iat, (jti, None))
    }

    pub fn dpop_proof(
        &self,
        htm: &str,
        htu: &str,
        iat: i64,
        token_and_jti: (&str, &str),
    ) -> String {
        self.sign_proof(htm, htu, iat, (token_and_jti.1, Some(token_and_jti.0)))
    }

    fn sign_proof(
        &self,
        htm: &str,
        htu: &str,
        iat: i64,
        jti_and_token: (&str, Option<&str>),
    ) -> String {
        let header = json!({
            "alg": "ES256",
            "typ": "dpop+jwt",
            "jwk": { "kty": "EC", "crv": "P-256", "x": self.x, "y": self.y }
        });
        let mut claims = json!({ "htm": htm, "htu": htu, "iat": iat, "jti": jti_and_token.0 });
        if let Some(tok) = jti_and_token.1 {
            claims["ath"] = Value::String(sha256_b64url(tok.as_bytes()));
        }
        let p0 = b64url_encode(&serde_json::to_vec(&header).unwrap());
        let p1 = b64url_encode(&serde_json::to_vec(&claims).unwrap());
        let signing_input = format!("{p0}.{p1}");
        let sig: P256Sig = self.signing.sign(signing_input.as_bytes());
        format!("{signing_input}.{}", b64url_encode(&sig.to_bytes()))
    }
}

#[derive(Clone)]
pub enum GrantMode {
    Active { epoch: i64 },
    Revoked { epoch: i64 },
    HttpStatus(u16),
}

pub struct FakeRelayState {
    pub base_url: String,
    pub signing_key: SigningKey,
    pub kid: String,
    pub link_approved: bool,
    pub machine_pubkey: Option<String>,
    pub machine_name: String,
    pub unlinked: bool,
    pub grant_mode: GrantMode,
    pub grant_calls: usize,
    pub reported_app_ports: Vec<u16>,
    pub reported_routes: Vec<Value>,
    pub legacy_card_fields: Vec<&'static str>,
}

pub struct FakeRelay {
    pub base_url: String,
    pub state: Arc<Mutex<FakeRelayState>>,
    handle: JoinHandle<()>,
}

impl FakeRelay {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let state = Arc::new(Mutex::new(FakeRelayState {
            base_url: base_url.clone(),
            signing_key,
            kid: "relay-k1".to_owned(),
            link_approved: false,
            machine_pubkey: None,
            machine_name: "test-box".to_owned(),
            unlinked: false,
            grant_mode: GrantMode::Active { epoch: 1 },
            grant_calls: 0,
            reported_app_ports: Vec::new(),
            reported_routes: Vec::new(),
            legacy_card_fields: Vec::new(),
        }));
        let app = Router::new()
            .route("/v1/link/start", post(handle_link_start))
            .route("/v1/link/poll", post(handle_link_poll))
            .route("/v1/machine/status", post(handle_machine_status))
            .route("/v1/machine/tunnel-token", post(handle_tunnel_token))
            .route("/v1/machine/grant", post(handle_grant))
            .route("/v1/machine/routes", post(handle_routes))
            .route("/v1/machine/origin", post(handle_origin))
            .route("/v1/machine/unlink", post(handle_unlink))
            .route("/.well-known/jwks.json", get(handle_jwks))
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

    pub fn approve_link(&self) {
        self.state.lock().unwrap().link_approved = true;
    }

    pub fn set_grant_mode(&self, mode: GrantMode) {
        self.state.lock().unwrap().grant_mode = mode;
    }

    pub fn grant_calls(&self) -> usize {
        self.state.lock().unwrap().grant_calls
    }

    pub fn sign_relay_jws(&self, claims: &RelayClaims) -> String {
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

#[derive(Deserialize)]
struct MachineClaimsCheck {
    iss: String,
    aud: String,
    htm: String,
    htu: String,
    bh: String,
}

struct MachineAuthExpect<'a> {
    aud: &'a str,
    path: &'a str,
    iss: &'a str,
    pubkey_b64: &'a str,
}

fn verify_machine_auth(
    headers: &HeaderMap,
    expect: MachineAuthExpect<'_>,
    body_bytes: &[u8],
) -> Result<(), StatusCode> {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("DynaMachine "))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let parts: Vec<&str> = auth.split('.').collect();
    if parts.len() != 3 {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let claims_raw = b64url_decode(parts[1]).map_err(|_| StatusCode::UNAUTHORIZED)?;
    let claims: MachineClaimsCheck =
        serde_json::from_slice(&claims_raw).map_err(|_| StatusCode::UNAUTHORIZED)?;
    if claims.iss != expect.iss
        || claims.aud != expect.aud
        || claims.htm != "POST"
        || claims.htu != expect.path
        || claims.bh != sha256_b64url(body_bytes)
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    let pk_bytes = b64url_decode(expect.pubkey_b64).map_err(|_| StatusCode::UNAUTHORIZED)?;
    let arr: [u8; 32] = pk_bytes.try_into().map_err(|_| StatusCode::UNAUTHORIZED)?;
    let vk = VerifyingKey::from_bytes(&arr).map_err(|_| StatusCode::UNAUTHORIZED)?;
    let sig_bytes = b64url_decode(parts[2]).map_err(|_| StatusCode::UNAUTHORIZED)?;
    let sig = Signature::from_slice(&sig_bytes).map_err(|_| StatusCode::UNAUTHORIZED)?;
    let msg = format!("{}.{}", parts[0], parts[1]);
    vk.verify(msg.as_bytes(), &sig)
        .map_err(|_| StatusCode::UNAUTHORIZED)
}

async fn handle_link_start(
    State(state): State<Arc<Mutex<FakeRelayState>>>,
    headers: HeaderMap,
    body: String,
) -> Result<Json<Value>, StatusCode> {
    let parsed: Value = serde_json::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let pubkey = parsed
        .get("pubkey")
        .and_then(Value::as_str)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let name = parsed
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("test-box");
    let mut guard = state.lock().unwrap();
    verify_machine_auth(
        &headers,
        MachineAuthExpect {
            aud: &guard.base_url,
            path: "/v1/link/start",
            iss: "link",
            pubkey_b64: pubkey,
        },
        body.as_bytes(),
    )?;
    if parsed.get("cardPort").is_some() {
        guard.legacy_card_fields.push("link_start");
    }
    guard.machine_pubkey = Some(pubkey.to_owned());
    guard.machine_name = name.to_owned();
    let pk_raw: [u8; 32] = b64url_decode(pubkey).unwrap().try_into().unwrap();
    let fp = fingerprint(&VerifyingKey::from_bytes(&pk_raw).unwrap());
    let base = guard.base_url.clone();
    Ok(Json(json!({
        "id": "lnk_test_1",
        "userCode": "ABCD-1234",
        "url": format!("{base}/link?code=ABCD-1234"),
        "fingerprint": fp,
        "expires": 2_000_000_000_000_i64
    })))
}

async fn handle_link_poll(
    State(state): State<Arc<Mutex<FakeRelayState>>>,
    headers: HeaderMap,
    body: String,
) -> Result<Json<Value>, StatusCode> {
    let parsed: Value = serde_json::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let id = parsed
        .get("id")
        .and_then(Value::as_str)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let guard = state.lock().unwrap();
    let pubkey = guard
        .machine_pubkey
        .as_deref()
        .ok_or(StatusCode::NOT_FOUND)?;
    verify_machine_auth(
        &headers,
        MachineAuthExpect {
            aud: &guard.base_url,
            path: "/v1/link/poll",
            iss: id,
            pubkey_b64: pubkey,
        },
        body.as_bytes(),
    )?;
    if !guard.link_approved {
        return Ok(Json(json!({ "status": "pending" })));
    }
    let info = build_machine_info(&guard);
    Ok(Json(json!({ "status": "linked", "machine": info })))
}

async fn handle_machine_status(
    State(state): State<Arc<Mutex<FakeRelayState>>>,
    headers: HeaderMap,
    body: String,
) -> Result<Json<Value>, StatusCode> {
    let guard = state.lock().unwrap();
    verify_linked_call(&guard, &headers, "/v1/machine/status", &body)?;
    Ok(Json(json!({ "machine": build_machine_info(&guard) })))
}

async fn handle_tunnel_token(
    State(state): State<Arc<Mutex<FakeRelayState>>>,
    headers: HeaderMap,
    body: String,
) -> Result<Json<Value>, StatusCode> {
    let guard = state.lock().unwrap();
    verify_linked_call(&guard, &headers, "/v1/machine/tunnel-token", &body)?;
    Ok(Json(json!({ "token": "fake-cf-tunnel-token-xyz" })))
}

async fn handle_grant(
    State(state): State<Arc<Mutex<FakeRelayState>>>,
    headers: HeaderMap,
    body: String,
) -> Result<Json<Value>, StatusCode> {
    let mut guard = state.lock().unwrap();
    verify_linked_call(&guard, &headers, "/v1/machine/grant", &body)?;
    guard.grant_calls += 1;
    match guard.grant_mode {
        GrantMode::Active { epoch } => Ok(Json(json!({ "active": true, "epoch": epoch }))),
        GrantMode::Revoked { epoch } => Ok(Json(json!({ "active": false, "epoch": epoch }))),
        GrantMode::HttpStatus(code) => {
            Err(StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR))
        }
    }
}

async fn handle_routes(
    State(state): State<Arc<Mutex<FakeRelayState>>>,
    headers: HeaderMap,
    body: String,
) -> Result<Json<Value>, StatusCode> {
    let parsed: Value = serde_json::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut guard = state.lock().unwrap();
    verify_linked_call(&guard, &headers, "/v1/machine/routes", &body)?;
    if let Some(arr) = parsed.get("routes").and_then(Value::as_array) {
        if arr.iter().any(|r| r.get("cards").is_some()) {
            guard.legacy_card_fields.push("routes");
        }
        guard.reported_routes = arr.clone();
    }
    Ok(Json(json!({ "ok": true })))
}

async fn handle_origin(
    State(state): State<Arc<Mutex<FakeRelayState>>>,
    headers: HeaderMap,
    body: String,
) -> Result<Json<Value>, StatusCode> {
    let parsed: Value = serde_json::from_str(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut guard = state.lock().unwrap();
    verify_linked_call(&guard, &headers, "/v1/machine/origin", &body)?;
    if parsed.get("cardPort").is_some() {
        guard.legacy_card_fields.push("origin");
    }
    if let Some(port) = parsed.get("appPort").and_then(Value::as_u64) {
        guard.reported_app_ports.push(port as u16);
    }
    Ok(Json(json!({ "ok": true })))
}

async fn handle_unlink(
    State(state): State<Arc<Mutex<FakeRelayState>>>,
    headers: HeaderMap,
    body: String,
) -> Result<Json<Value>, StatusCode> {
    let mut guard = state.lock().unwrap();
    verify_linked_call(&guard, &headers, "/v1/machine/unlink", &body)?;
    guard.unlinked = true;
    Ok(Json(json!({ "ok": true })))
}

async fn handle_jwks(State(state): State<Arc<Mutex<FakeRelayState>>>) -> Json<KeySet> {
    let guard = state.lock().unwrap();
    let jwk = OkpJwk {
        kty: "OKP".to_owned(),
        crv: "Ed25519".to_owned(),
        x: public_key_b64url(&guard.signing_key),
        kid: guard.kid.clone(),
        alg: Some("EdDSA".to_owned()),
        key_use: Some("sig".to_owned()),
    };
    Json(KeySet { keys: vec![jwk] })
}

fn verify_linked_call(
    guard: &FakeRelayState,
    headers: &HeaderMap,
    path: &str,
    body: &str,
) -> Result<(), StatusCode> {
    let pubkey = guard
        .machine_pubkey
        .as_deref()
        .ok_or(StatusCode::NOT_FOUND)?;
    verify_machine_auth(
        headers,
        MachineAuthExpect {
            aud: &guard.base_url,
            path,
            iss: TEST_MACHINE_ID,
            pubkey_b64: pubkey,
        },
        body.as_bytes(),
    )?;
    if guard.unlinked {
        return Err(StatusCode::GONE);
    }
    Ok(())
}

fn build_machine_info(guard: &FakeRelayState) -> MachineInfo {
    MachineInfo {
        id: TEST_MACHINE_ID.to_owned(),
        name: guard.machine_name.clone(),
        owner: Owner {
            id: TEST_OWNER_ID.to_owned(),
            name: "Aria".to_owned(),
        },
        epoch: 1,
        status: "active".to_owned(),
        app: TEST_ORIGIN.to_owned(),
        cards: None,
        relay: guard.base_url.clone(),
    }
}

#[derive(Serialize)]
pub struct MintClaimArgs<'a> {
    pub origin: &'a str,
    pub jkt: &'a str,
    pub dev: &'a str,
    pub epoch: i64,
    pub nonce: &'a str,
    pub now: i64,
}

pub fn make_mint_claims(relay: &FakeRelay, args: MintClaimArgs<'_>) -> RelayClaims {
    RelayClaims {
        op: "mint".to_owned(),
        iss: relay.base_url.clone(),
        aud: TEST_MACHINE_ID.to_owned(),
        sub: TEST_OWNER_ID.to_owned(),
        dev: args.dev.to_owned(),
        epoch: args.epoch,
        jkt: args.jkt.to_owned(),
        origin: args.origin.to_owned(),
        nonce: args.nonce.to_owned(),
        iat: args.now,
        exp: args.now + 60,
    }
}

pub fn make_revoke_claims(
    relay: &FakeRelay,
    dev: &str,
    epoch: i64,
    nonce: &str,
    now: i64,
) -> RelayClaims {
    RelayClaims {
        op: "revoke".to_owned(),
        iss: relay.base_url.clone(),
        aud: TEST_MACHINE_ID.to_owned(),
        sub: String::new(),
        dev: dev.to_owned(),
        epoch,
        jkt: String::new(),
        origin: String::new(),
        nonce: nonce.to_owned(),
        iat: now,
        exp: now + 60,
    }
}
