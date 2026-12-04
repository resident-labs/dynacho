use std::sync::{Arc, Mutex};

use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::runtime::{METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE, SandboxEnsureRes};
use nacho_contracts::services;
use nacho_kernel::{BoxFuture, Context, KernelError, Manifest, Payload, PluginInstance};

use super::*;

const INCUS_ENDPOINT: &str = "https://incus.example.test:8443";
const HTTP_PLUGIN_ID: &str = "nacho.host.http-local";
const LOWER_PLUGIN_ID: &str = "test.lower-tier";
const LOWER: &str = "service.test_lower_tier";
const ROUTER: &str = "service.sandbox_router";
const ROOMS: &str = "service.dyna_rooms";
const OWNER_TOKEN: &str = "top-secret";

#[derive(Default)]
struct Trace {
    instance: Option<String>,
    lower_session: Option<String>,
    operations: Vec<&'static str>,
}

impl Trace {
    fn incus(&mut self, request: HttpRequest) -> (u16, String) {
        let path = request.url.strip_prefix(INCUS_ENDPOINT).unwrap();
        let path = path.split('?').next().unwrap();
        let body: Value = request
            .body
            .as_deref()
            .map_or(Value::Null, |body| serde_json::from_str(body).unwrap());
        let sync = |metadata: Value| {
            (
                200,
                json!({ "type": "sync", "metadata": metadata }).to_string(),
            )
        };
        let instance_path = self
            .instance
            .as_ref()
            .map(|name| format!("/1.0/instances/{name}"));
        let suffix = instance_path
            .as_deref()
            .and_then(|prefix| path.strip_prefix(prefix));
        match (request.method.as_str(), path, suffix) {
            ("GET", _, Some("")) => sync(json!({
                "name": self.instance, "status": "Running", "type": "container",
                "created_at": "2026-12-03T00:00:00Z"
            })),
            ("GET", path, None)
                if self.instance.is_none() && path.starts_with("/1.0/instances/nacho-") =>
            {
                (404, "{}".to_owned())
            }
            ("POST", "/1.0/instances", _) => {
                assert!(self.instance.is_none());
                self.instance = Some(body["name"].as_str().unwrap().to_owned());
                self.operations.push("create");
                sync(json!({}))
            }
            ("POST", _, Some("/exec")) => {
                assert!(body["command"][2].as_str().unwrap().contains("mkdir -p"));
                self.operations.push("prepare");
                sync(json!({ "return": 0 }))
            }
            ("GET", _, Some("/files")) => {
                assert!(request.url.contains("path=/var/lib/nacho/incus-exec/"));
                self.operations.push("prepare failed");
                (200, "1 0 0\n".to_owned())
            }
            ("PUT", _, Some("/state")) => {
                assert_eq!(body["action"], "stop");
                sync(json!({}))
            }
            ("DELETE", _, Some("")) => {
                self.instance = None;
                self.operations.push("delete");
                sync(json!({}))
            }
            (method, path, _) => panic!("unexpected Incus request {method} {path}"),
        }
    }

    fn lower(&mut self, method: &str, input: Value) -> Result<Payload, KernelError> {
        match method {
            METHOD_SANDBOX_CAPACITY => Payload::json(&json!({
                "available_slots": 1, "healthy": true, "active_sessions": 0,
            })),
            METHOD_SANDBOX_ENSURE => {
                let sid = input["session_id"].as_str().unwrap();
                assert!(self.lower_session.is_none());
                self.lower_session = Some(sid.to_owned());
                self.operations.push("lower ensure");
                Payload::json(&SandboxEnsureRes {
                    session_id: sid.to_owned(),
                    runtime_id: LOWER_PLUGIN_ID.to_owned(),
                    ready: true,
                    instance_id: Some("lower-box".to_owned()),
                    detail: None,
                })
            }
            "clear" => {
                assert_eq!(
                    input["session_id"].as_str(),
                    self.lower_session.take().as_deref()
                );
                self.operations.push("lower clear");
                Payload::json(&json!({ "session_id": input["session_id"], "cleared": true }))
            }
            _ => panic!("unexpected lower-tier method {method}"),
        }
    }
}

struct Fixture {
    id: &'static str,
    service: &'static str,
    trace: Arc<Mutex<Trace>>,
}

impl PluginInstance for Fixture {
    fn describe(&self) -> Manifest {
        Manifest {
            id: self.id.to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![self.service.to_owned()],
            requires: vec![],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            ctx.provide_service(self.service)?;
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            let mut trace = self.trace.lock().unwrap();
            assert_eq!(service, self.service);
            if service == services::HTTP {
                assert_eq!(method, "request");
                let (status, body) = trace.incus(input.parse_json()?);
                Payload::json(&HttpResponse {
                    status,
                    headers: Default::default(),
                    body,
                })
            } else if method == METHOD_SANDBOX_CAPACITY {
                trace.lower(method, Value::Null)
            } else {
                trace.lower(method, input.parse_json()?)
            }
        })
    }
}

async fn call(host: &DynachoHost, service: &str, method: &str, input: Value) -> Payload {
    host.kernel
        .call_service(service, method, Payload::json(&input).unwrap())
        .await
        .unwrap()
}

async fn mount_fixtures(host: &DynachoHost, trace: &Arc<Mutex<Trace>>) {
    let http = Arc::new(Fixture {
        id: HTTP_PLUGIN_ID,
        service: services::HTTP,
        trace: Arc::clone(trace),
    });
    host.kernel
        .reload_plugin(HTTP_PLUGIN_ID, http, None)
        .await
        .unwrap();
    let lower = Arc::new(Fixture {
        id: LOWER_PLUGIN_ID,
        service: LOWER,
        trace: Arc::clone(trace),
    });
    host.kernel
        .register_plugin(lower, Payload::empty())
        .await
        .unwrap();
    call(
        host,
        services::RUNTIMES,
        "register",
        json!({ "target": {
        "id": LOWER_PLUGIN_ID, "plugin_id": LOWER_PLUGIN_ID, "service": LOWER,
        "label": "Lower tier", "icon": "box", "description": "test sandbox", "readiness": "ready"
    } }),
    )
    .await;
    call(
        host,
        "service.runtime.incus",
        "configure",
        json!({
            "endpoint": INCUS_ENDPOINT, "auth_token": "test-token", "workspace_dir": "/workspace"
        }),
    )
    .await;
    call(
        host,
        ROUTER,
        "configure",
        json!({ "tiers": [
        { "runtime_id": "incus", "priority": 10, "enabled": true },
        { "runtime_id": LOWER_PLUGIN_ID, "priority": 20, "enabled": true }
    ] }),
    )
    .await;
}

async fn start_boxed_child(owner: &axum::Router) -> (String, String) {
    create_smoke_profile(owner).await;
    let (status, room) = send_owner_post(
        owner,
        OWNER_TOKEN,
        ROOMS,
        "create_room",
        json!({
            "name": "failover", "root_profile": "smoke"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{room}");
    let room_id = room["room"]["id"].as_str().unwrap();
    let (status, child) = send_owner_post(
        owner,
        OWNER_TOKEN,
        ROOMS,
        "owner_start_session",
        json!({
            "room_id": room_id, "name": "child", "parent": room["root_session"]["id"],
            "profile": "smoke", "runtime": "sandbox-router"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{child}");
    (
        room_id.to_owned(),
        child["session"]["id"].as_str().unwrap().to_owned(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn incus_prepare_failure_rolls_back_before_failover_and_close_clears_the_pin() {
    let host = DynachoHost::boot_in_memory(&PluginsConfig::default(), false)
        .await
        .unwrap();
    let trace = Arc::new(Mutex::new(Trace::default()));
    mount_fixtures(&host, &trace).await;
    let owner = build_router(&host, Some(OWNER_TOKEN.to_owned()));
    let (room_id, session_id) = start_boxed_child(&owner).await;
    let ensured: SandboxEnsureRes = call(
        &host,
        ROUTER,
        METHOD_SANDBOX_ENSURE,
        json!({ "session_id": session_id }),
    )
    .await
    .parse_json()
    .unwrap();
    assert!(ensured.ready);
    assert_eq!(ensured.runtime_id, LOWER_PLUGIN_ID);

    let (status, closed) = send_owner_post(
        &owner,
        OWNER_TOKEN,
        ROOMS,
        "owner_close_session",
        json!({
            "room_id": room_id, "session_id": session_id
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["closed"], json!([session_id]));
    assert_eq!(
        trace.lock().unwrap().operations,
        [
            "create",
            "prepare",
            "prepare failed",
            "delete",
            "lower ensure",
            "lower clear"
        ]
    );
    let pins: Value = call(&host, ROUTER, "list_pins", Value::Null)
        .await
        .parse_json()
        .unwrap();
    assert_eq!(pins, json!([]));
    host.shutdown().await;
}
