use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvConflict, KvEntry, KvGetReq, KvGetRes, KvListReq,
    KvListRes,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::api::{self, CallMeta, LinkState};
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::http;
use crate::manifest::{ROOMS_PLUGIN_ID, SERVICE};
use crate::models::{AllowRes, EndpointRes, LinkEnvelope, MintTokenRes, RevokeSessionRes};

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    forwarded: Mutex<Vec<(String, String, LinkEnvelope)>>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (services::STORAGE, "kv_batch") => self.kv_batch(input),
            _ => {
                let env: LinkEnvelope = decode(input)?;
                self.forwarded
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((service.to_owned(), method.to_owned(), env.clone()));
                Ok(json!({
                    "echo_session": env.session_id,
                    "echo_room": env.room_id,
                    "echo_payload": env.payload
                }))
            }
        }
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input)?;
        let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let (value, version) = match guard.get(&(req.namespace, req.key)) {
            Some((v, ver)) => (Some(v.clone()), *ver),
            None => (None, 0),
        };
        encode(&KvGetRes { value, version })
    }

    fn kv_list(&self, input: Value) -> Result<Value, HostError> {
        let req: KvListReq = decode(input)?;
        let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let entries = guard
            .iter()
            .filter(|((ns, k), _)| ns == &req.namespace && k.starts_with(&req.prefix))
            .map(|((_, k), (v, _))| KvEntry {
                key: k.clone(),
                value: v.clone(),
            })
            .collect();
        encode(&KvListRes { entries })
    }

    fn kv_batch(&self, input: Value) -> Result<Value, HostError> {
        let req: KvBatchReq = decode(input)?;
        let mut guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = guard.clone();
        let mut versions = Vec::with_capacity(req.ops.len());
        let mut conflicts = Vec::new();
        for op in req.ops {
            apply_op(&mut next, op, &mut versions, &mut conflicts);
        }
        if !conflicts.is_empty() {
            return encode(&KvBatchRes {
                applied: false,
                versions: Vec::new(),
                conflicts,
            });
        }
        *guard = next;
        encode(&KvBatchRes {
            applied: true,
            versions,
            conflicts: Vec::new(),
        })
    }
}

fn apply_op(
    store: &mut BTreeMap<(String, String), (Value, u64)>,
    op: KvBatchOp,
    versions: &mut Vec<u64>,
    conflicts: &mut Vec<KvConflict>,
) {
    let (ns, key, expected, value) = match op {
        KvBatchOp::Put {
            namespace,
            key,
            value,
            expected_version,
        } => (namespace, key, expected_version, Some(value)),
        KvBatchOp::Delete {
            namespace,
            key,
            expected_version,
        } => (namespace, key, expected_version, None),
    };
    let cur = store.get(&(ns.clone(), key.clone())).map_or(0, |(_, v)| *v);
    if let Some(exp) = expected
        && exp != cur
    {
        conflicts.push(KvConflict {
            namespace: ns,
            key,
            expected_version: exp,
            actual_version: cur,
        });
        return;
    }
    match value {
        Some(v) => {
            store.insert((ns, key), (v, cur + 1));
            versions.push(cur + 1);
        }
        None => {
            store.remove(&(ns, key));
            versions.push(0);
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

    fn now_ms(&self) -> i64 {
        1_700_000_000_000
    }
}

async fn call_link(
    state: &LinkState,
    host: &FakeHost,
    caller: Option<&str>,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    let meta = CallMeta {
        caller,
        service: SERVICE,
        method,
    };
    api::dispatch(state, host, meta, input).await
}

async fn send_raw_http(addr: std::net::SocketAddr, raw_req: &str) -> Result<String, std::io::Error> {
    let mut stream = TcpStream::connect(addr).await?;
    stream.write_all(raw_req.as_bytes()).await?;
    let mut out = Vec::new();
    stream.read_to_end(&mut out).await?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

#[tokio::test]
async fn mint_and_revoke_require_dyna_rooms_caller() {
    let state = LinkState::new("http://127.0.0.1:9999".to_owned());
    let host = FakeHost::default();
    let mint_req = json!({ "room_id": "r1", "session_id": "s1" });

    assert_eq!(
        call_link(&state, &host, None, "mint_token", mint_req.clone())
            .await
            .unwrap_err()
            .code,
        "forbidden"
    );
    assert_eq!(
        call_link(&state, &host, Some("other.plugin"), "mint_token", mint_req.clone())
            .await
            .unwrap_err()
            .code,
        "forbidden"
    );
    let minted: MintTokenRes = decode(
        call_link(&state, &host, Some(ROOMS_PLUGIN_ID), "mint_token", mint_req)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(minted.url, "http://127.0.0.1:9999");
    assert_eq!(minted.token.len(), 64);

    let ep: EndpointRes = decode(
        call_link(&state, &host, None, "endpoint", Value::Null)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ep.url, "http://127.0.0.1:9999");

    assert_eq!(
        call_link(&state, &host, None, "revoke_session", json!({"session_id": "s1"}))
            .await
            .unwrap_err()
            .code,
        "forbidden"
    );
    let revoked: RevokeSessionRes = decode(
        call_link(
            &state,
            &host,
            Some(ROOMS_PLUGIN_ID),
            "revoke_session",
            json!({"session_id": "s1"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(revoked.revoked, 1);
}

#[tokio::test]
async fn allow_requires_caller_rejects_self_and_blocks_cross_plugin_overwrite() {
    let state = LinkState::new("http://127.0.0.1:9999".to_owned());
    let host = FakeHost::default();

    assert_eq!(
        call_link(
            &state,
            &host,
            None,
            "allow",
            json!({"service": "service.dyna_rooms", "methods": ["link_tool"]}),
        )
        .await
        .unwrap_err()
        .code,
        "forbidden"
    );
    assert_eq!(
        call_link(
            &state,
            &host,
            Some("dyna.rooms"),
            "allow",
            json!({"service": SERVICE, "methods": ["mint_token"]}),
        )
        .await
        .unwrap_err()
        .code,
        "forbidden"
    );
    let ok: AllowRes = decode(
        call_link(
            &state,
            &host,
            Some("dyna.rooms"),
            "allow",
            json!({"service": "service.dyna_rooms", "methods": ["link_tool"]}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(ok.allowed);

    assert_eq!(
        call_link(
            &state,
            &host,
            Some("evil.plugin"),
            "allow",
            json!({"service": "service.dyna_rooms", "methods": ["owner_post"]}),
        )
        .await
        .unwrap_err()
        .code,
        "forbidden"
    );
}

#[tokio::test]
async fn link_call_enforces_auth_allowlist_envelope_stamping_and_revocation() {
    let state = LinkState::new("http://127.0.0.1:9999".to_owned());
    let host = FakeHost::default();
    let minted: MintTokenRes = decode(
        call_link(
            &state,
            &host,
            Some(ROOMS_PLUGIN_ID),
            "mint_token",
            json!({"room_id": "room_1", "session_id": "ses_worker"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let _ = call_link(
        &state,
        &host,
        Some(ROOMS_PLUGIN_ID),
        "allow",
        json!({"service": "service.dyna_rooms", "methods": ["link_tool"]}),
    )
    .await
    .unwrap();

    let body = serde_json::to_vec(&json!({
        "service": "service.dyna_rooms",
        "method": "link_tool",
        "payload": {"session_id": "spoofed", "tool_name": "post"}
    }))
    .unwrap();
    assert_eq!(http::handle_link_call(&host, None, &body).await.0, 401);

    let auth = format!("Bearer {}", minted.token);
    let blocked = serde_json::to_vec(
        &json!({"service": "service.storage", "method": "kv_get", "payload": {}}),
    )
    .unwrap();
    assert_eq!(http::handle_link_call(&host, Some(&auth), &blocked).await.0, 403);

    let (status, resp) = http::handle_link_call(&host, Some(&auth), &body).await;
    assert_eq!(status, 200);
    assert_eq!(resp["ok"], true);
    assert_eq!(resp["result"]["echo_session"], "ses_worker");
    assert_eq!(resp["result"]["echo_room"], "room_1");

    let _ = call_link(
        &state,
        &host,
        Some(ROOMS_PLUGIN_ID),
        "revoke_session",
        json!({"session_id": "ses_worker"}),
    )
    .await
    .unwrap();
    assert_eq!(http::handle_link_call(&host, Some(&auth), &body).await.0, 401);
}

#[tokio::test]
async fn plugin_deactivated_removes_owned_allowlist_entries() {
    let state = LinkState::new("http://127.0.0.1:9999".to_owned());
    let host = FakeHost::default();
    let _ = call_link(
        &state,
        &host,
        Some("dyna.rooms"),
        "allow",
        json!({"service": "service.dyna_rooms", "methods": ["link_tool"]}),
    )
    .await
    .unwrap();
    let _ = call_link(
        &state,
        &host,
        Some("dyna.goals"),
        "allow",
        json!({"service": "service.dyna_goals", "methods": ["set"]}),
    )
    .await
    .unwrap();

    let removed = api::on_plugin_deactivated(&host, "dyna.rooms").await.unwrap();
    assert_eq!(removed, 1);
    assert!(crate::store::get_allow(&host, "service.dyna_rooms").await.unwrap().is_none());
    assert!(crate::store::get_allow(&host, "service.dyna_goals").await.unwrap().is_some());
}

#[tokio::test]
async fn loopback_http_health_and_call_round_trip() {
    let host = Arc::new(FakeHost::default());
    let server = http::spawn_server("127.0.0.1:0", Arc::clone(&host))
        .await
        .unwrap();
    let state = LinkState::new(format!("http://{}", server.addr));
    let minted: MintTokenRes = decode(
        call_link(
            &state,
            &host,
            Some(ROOMS_PLUGIN_ID),
            "mint_token",
            json!({"room_id": "r_http", "session_id": "s_http"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let _ = call_link(
        &state,
        &host,
        Some(ROOMS_PLUGIN_ID),
        "allow",
        json!({"service": "service.dyna_rooms", "methods": ["link_tool"]}),
    )
    .await
    .unwrap();

    let health = send_raw_http(
        server.addr,
        &format!("GET /link/health HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", server.addr),
    )
    .await
    .unwrap();
    assert!(health.contains("200 OK") && health.contains("\"ok\":true"));

    let payload = json!({
        "service": "service.dyna_rooms",
        "method": "link_tool",
        "payload": {"ping": 1}
    })
    .to_string();
    let req = format!(
        "POST /link/call HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        server.addr,
        minted.token,
        payload.len(),
        payload
    );
    let resp = send_raw_http(server.addr, &req).await.unwrap();
    assert!(resp.contains("200 OK") && resp.contains("\"echo_session\":\"s_http\""));
}
