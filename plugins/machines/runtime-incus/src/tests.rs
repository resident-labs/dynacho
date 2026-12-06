#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use nacho_contracts::compute::{ComputeState, ComputeStatus};
use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::projects::{GitDiffRes, GitStatusRes};
use nacho_contracts::runtime::{RegisterRuntimeReq, RuntimeReadiness};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvPutReq};
use nacho_contracts::tools::{InvokeToolRes, ListToolsRes};
use sandbox_binding::{
    METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL,
    METHOD_SANDBOX_LIST_TOOLS, SandboxCapacityRes, SandboxEnsureRes,
};
use serde_json::{Value, json};

use crate::api;
use crate::client::instance_name_for_session;
use crate::host::{Gate, Host, HostError, HostFuture, decode};
use crate::manifest::{SERVICE, TOPIC_SWEEP};
use crate::sweep;

const CREATED_AT: &str = "2026-12-02T00:00:00Z";

const CAPTURE_URL: &str = "/files?path=/var/lib/nacho/incus-exec/";

fn capture_body(code: i32, stdout: &[u8], stderr: &[u8]) -> String {
    let encoded = STANDARD.encode([stdout, stderr].concat());
    format!("{code} {} {}\n{encoded}", stdout.len(), stderr.len())
}

#[derive(PartialEq, Eq)]
enum FixtureUrl {
    Contains(String),
    ExactPath(String),
}

impl FixtureUrl {
    fn matches(&self, url: &str) -> bool {
        match self {
            Self::Contains(part) => url.contains(part),
            Self::ExactPath(path) => url
                .split_once("://")
                .and_then(|(_, rest)| rest.split_once('/'))
                .is_some_and(|(_, rest)| rest.split('?').next() == path.strip_prefix('/')),
        }
    }
}

type HttpFixture = (String, FixtureUrl, HttpResponse);

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
    http_calls: Mutex<Vec<HttpRequest>>,
    http_once: Mutex<Vec<HttpFixture>>,
    http_replies: Mutex<Vec<HttpFixture>>,
    registered: Mutex<Vec<RegisterRuntimeReq>>,
    session_log: activity::SessionLog,
    emitted: Mutex<Vec<String>>,
    logs: Mutex<Vec<(String, String)>>,
    reject_put: Mutex<Option<String>>,
    now_ms: Mutex<u64>,
}

impl FakeHost {
    fn push_http_once(&self, method: &str, url_contains: &str, status: u16, body: &str) {
        self.push_http_reply(
            method,
            FixtureUrl::Contains(url_contains.to_owned()),
            status,
            body,
        );
    }

    fn push_http_reply(&self, method: &str, url: FixtureUrl, status: u16, body: &str) {
        self.http_once.lock().unwrap().push((
            method.to_owned(),
            url,
            HttpResponse {
                status,
                headers: BTreeMap::new(),
                body: body.to_owned(),
            },
        ));
    }

    fn set_http_json(&self, method: &str, url_contains: &str, status: u16, body: Value) {
        self.set_http_text(method, url_contains, status, &body.to_string());
    }

    fn set_http_text(&self, method: &str, url_contains: &str, status: u16, body: &str) {
        self.set_http_resp(
            method,
            url_contains,
            HttpResponse {
                status,
                headers: BTreeMap::new(),
                body: body.to_owned(),
            },
        );
    }

    fn mock_capture(&self, code: i32, stdout: &str) {
        self.set_http_text("GET", CAPTURE_URL, 200, &capture_body(code, stdout.as_bytes(), b""));
    }

    fn mock_incus_instance(&self, name: &str, status: &str) {
        self.set_instance_json(name, instance_envelope(name, status, CREATED_AT));
    }

    fn mock_stopped_without_snapshots(&self, name: &str, stamp: &str) {
        self.set_instance_json(name, instance_envelope(name, "Stopped", stamp));
        self.set_http_json(
            "GET",
            &format!("/1.0/instances/{name}/snapshots"),
            200,
            json!({"type":"sync", "metadata":[]}),
        );
    }

    fn set_instance_json(&self, name: &str, body: Value) {
        self.set_http_reply(
            "GET",
            instance_url(name),
            HttpResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: body.to_string(),
            },
        );
    }

    fn mock_new_instance(&self, name: &str) {
        self.push_http_reply("GET", instance_url(name), 404, "{}");
        self.mock_incus_instance(name, "Running");
    }

    fn set_http_resp(&self, method: &str, url_contains: &str, resp: HttpResponse) {
        self.set_http_reply(method, FixtureUrl::Contains(url_contains.to_owned()), resp);
    }

    fn set_http_reply(&self, method: &str, url: FixtureUrl, resp: HttpResponse) {
        let mut replies = self.http_replies.lock().unwrap();
        replies.retain(|(m, pat, _)| !(m == method && pat == &url));
        replies.push((method.to_owned(), url, resp));
    }

    fn handle_http(&self, input: Value) -> Result<Value, HostError> {
        let req: HttpRequest = decode(input)?;
        self.http_calls.lock().unwrap().push(req.clone());
        {
            let mut once = self.http_once.lock().unwrap();
            if let Some(idx) = once
                .iter()
                .position(|(m, pat, _)| m == &req.method && pat.matches(&req.url))
            {
                let (_, _, resp) = once.remove(idx);
                return Ok(serde_json::to_value(resp).unwrap());
            }
        }
        let replies = self.http_replies.lock().unwrap();
        let resp = replies
            .iter()
            .rev()
            .find(|(m, pat, _)| m == &req.method && pat.matches(&req.url))
            .map(|(_, _, resp)| resp.clone())
            .unwrap_or(HttpResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: json!({ "type": "sync", "status_code": 200, "metadata": {} }).to_string(),
            });
        Ok(serde_json::to_value(resp).unwrap())
    }

    fn kv_list(&self, input: Value) -> Result<Value, HostError> {
        let ns = input.get("namespace").and_then(Value::as_str).unwrap_or("");
        let prefix = input.get("prefix").and_then(Value::as_str).unwrap_or("");
        let entries: Vec<Value> = self
            .store
            .lock()
            .unwrap()
            .iter()
            .filter(|((n, k), _)| n == ns && k.starts_with(prefix))
            .map(|((_, k), v)| json!({ "key": k, "value": v }))
            .collect();
        Ok(json!({ "entries": entries }))
    }
}

fn instance_url(name: &str) -> FixtureUrl {
    FixtureUrl::ExactPath(format!("/1.0/instances/{name}"))
}

fn instance_envelope(name: &str, status: &str, created_at: &str) -> Value {
    json!({ "type": "sync", "metadata": { "name": name, "status": status, "created_at": created_at } })
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let res = match (service, method) {
            (services::STORAGE, "kv_get") => {
                let req: KvGetReq = decode(input).unwrap();
                let val = self.store.lock().unwrap().get(&(req.namespace, req.key)).cloned();
                Ok(json!({ "value": val }))
            }
            (services::STORAGE, "kv_put") => {
                let req: KvPutReq = decode(input).unwrap();
                if self.reject_put.lock().unwrap().as_ref() == Some(&req.key) {
                    Err(HostError::new("test_write_failed", req.key))
                } else {
                    self.store.lock().unwrap().insert((req.namespace, req.key), req.value);
                    Ok(Value::Null)
                }
            }
            (services::STORAGE, "kv_delete") => {
                let req: KvDeleteReq = decode(input).unwrap();
                self.store.lock().unwrap().remove(&(req.namespace, req.key));
                Ok(Value::Null)
            }
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (services::RUNTIMES, "register") => {
                self.registered.lock().unwrap().push(decode(input).unwrap());
                Ok(Value::Null)
            }
            (services::RUNTIMES, "unregister") | (services::TIMER, "schedule" | "cancel") => {
                Ok(Value::Null)
            }
            (services::HTTP, "request") => self.handle_http(input),
            (services::SESSION, _) => self.session_log.call(method, input),
            _ => Err(HostError::new("unknown", format!("{service}.{method}"))),
        };
        Box::pin(async move { res })
    }

    fn emit<'a>(&'a self, topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.emitted.lock().unwrap().push(topic.to_owned());
        Box::pin(async { Ok(()) })
    }

    fn log(&self, level: &str, message: &str) {
        self.logs
            .lock()
            .unwrap()
            .push((level.to_owned(), message.to_owned()));
    }

    fn now_ms(&self) -> u64 {
        *self.now_ms.lock().unwrap()
    }
}

fn configure_payload() -> Value {
    json!({
        "endpoint": "https://incus.example.test:8443",
        "auth_token": "incus-secret-token",
        "image": "ubuntu:24.04",
        "image_server": "https://docker.io",
        "max_concurrent": 4,
        "idle_stop_secs": 300
    })
}

#[test]
fn instance_name_sanitizes_and_stays_within_incus_limits() {
    let simple = instance_name_for_session("ses_01ABC");
    assert!(simple.starts_with("nacho-ses-01abc-"));
    assert!(simple.len() <= 63);
    assert!(simple.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));

    let long = instance_name_for_session(&"X".repeat(120));
    assert!(long.len() <= 63);
    assert!(!long.ends_with('-'));

    assert_ne!(
        instance_name_for_session("ses/a"),
        instance_name_for_session("ses_a")
    );
}

#[tokio::test]
async fn mount_unconfigured_registers_needs_auth_and_unhealthy_capacity() {
    let host = FakeHost::default();
    let gate = Gate::default();
    api::mount(&host).await.unwrap();

    {
        let reg = host.registered.lock().unwrap();
        assert_eq!(reg.len(), 1);
        assert_eq!(reg[0].target.id, "incus");
        assert_eq!(reg[0].target.readiness, RuntimeReadiness::NeedsAuth);
        assert!(reg[0].target.inventory.is_none());
    }

    let cap: SandboxCapacityRes = decode(
        api::dispatch(&host, &gate, SERVICE, METHOD_SANDBOX_CAPACITY, Value::Null)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!cap.healthy);
    assert_eq!(cap.available_slots, None);
}

#[tokio::test]
async fn configure_https_requires_bearer_token_and_disconnect_resets() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let _ = api::dispatch(
        &host,
        &gate,
        SERVICE,
        "configure",
        json!({ "endpoint": "https://incus.example.test:8443" }),
    )
    .await
    .unwrap();
    {
        let reg = host.registered.lock().unwrap();
        assert_eq!(reg.last().unwrap().target.readiness, RuntimeReadiness::NeedsAuth);
    }

    let _ = api::dispatch(&host, &gate, SERVICE, "configure", configure_payload())
        .await
        .unwrap();
    let stored = api::load_config(&host).await.unwrap();
    assert!(stored.is_configured());
    assert_eq!(stored.auth_mode_label(), "Bearer token");
    {
        let reg = host.registered.lock().unwrap();
        assert_eq!(reg.last().unwrap().target.readiness, RuntimeReadiness::Ready);
    }

    let _ = api::dispatch(&host, &gate, SERVICE, "disconnect", Value::Null)
        .await
        .unwrap();
    let reg = host.registered.lock().unwrap();
    assert_eq!(reg.last().unwrap().target.readiness, RuntimeReadiness::NeedsAuth);
}

#[tokio::test]
async fn sandbox_ensure_creates_oci_container_and_waits_for_async_op() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let name = instance_name_for_session("ses-oci");

    api::dispatch(&host, &gate, SERVICE, "configure", configure_payload())
        .await
        .unwrap();
    host.mock_new_instance(&name);
    host.set_http_json(
        "POST",
        "/1.0/instances",
        202,
        json!({ "type": "async", "operation": "/1.0/operations/op-create" }),
    );
    let exec_ok = json!({ "type": "sync", "metadata": { "return": 0 } });
    host.set_http_json("POST", &format!("/1.0/instances/{name}/exec"), 200, exec_ok);
    host.mock_capture(0, "");
    host.set_http_json(
        "GET",
        "/1.0/operations/op-create/wait",
        200,
        json!({ "type": "sync", "metadata": { "id": "op-create", "err": "", "status_code": 200 } }),
    );

    let ensured: SandboxEnsureRes =
        decode(dispatch_ok(&host, &gate, METHOD_SANDBOX_ENSURE, json!({ "session_id": "ses-oci" })).await)
            .unwrap();
    assert!(ensured.ready);
    assert_eq!(ensured.runtime_id, "incus");
    assert!(ensured.detail.unwrap().contains(&name));

    let calls = host.http_calls.lock().unwrap();
    let create = calls
        .iter()
        .find(|c| c.method == "POST" && c.url.ends_with("/1.0/instances"))
        .unwrap();
    assert_eq!(
        create.headers.get("authorization").map(String::as_str),
        Some("Bearer incus-secret-token")
    );
    let body: Value = serde_json::from_str(create.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["name"], name);
    assert_eq!(body["type"], "container");
    assert_eq!(body["source"]["type"], "image");
    assert_eq!(body["source"]["protocol"], "oci");
    assert_eq!(body["source"]["alias"], "ubuntu:24.04");
    assert_eq!(body["config"]["limits.cpu"], "4");
    assert_eq!(body["config"]["limits.memory"], "8192MiB");
    assert_eq!(body["config"]["limits.processes"], "4096");
    let exec = calls
        .iter()
        .find(|c| c.method == "POST" && c.url.ends_with(&format!("/1.0/instances/{name}/exec")))
        .unwrap();
    let exec_body: Value = serde_json::from_str(exec.body.as_deref().unwrap()).unwrap();
    assert_eq!(exec_body["cwd"], "/");
    assert_eq!(exec_body["record-output"], false);
    assert!(exec_body["command"][2].as_str().unwrap().contains("mkdir -p -- '\\''/workspace'\\''"));
}

#[tokio::test]
async fn sandbox_ensure_supports_vm_flag_and_cow_snapshot_clone() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let name = instance_name_for_session("ses-vm");

    api::dispatch(
        &host,
        &gate,
        SERVICE,
        "configure",
        json!({
            "endpoint": "http://127.0.0.1:8443",
            "vm": true,
            "cpu_milli": 1500,
            "base_snapshot": "golden-box/v1",
            "image": ""
        }),
    )
    .await
    .unwrap();
    host.mock_new_instance(&name);
    host.set_http_json(
        "POST",
        "/1.0/instances",
        202,
        json!({ "type": "async", "operation": "/1.0/operations/op-clone" }),
    );
    let exec_ok = json!({ "type": "sync", "metadata": { "return": 0 } });
    host.set_http_json("POST", &format!("/1.0/instances/{name}/exec"), 200, exec_ok);
    host.mock_capture(0, "");
    host.set_http_json(
        "GET",
        "/1.0/operations/op-clone/wait",
        200,
        json!({ "type": "sync", "metadata": { "id": "op-clone", "err": "", "status_code": 200 } }),
    );

    let _ = api::dispatch(
        &host,
        &gate,
        SERVICE,
        METHOD_SANDBOX_ENSURE,
        json!({ "session_id": "ses-vm" }),
    )
    .await
    .unwrap();

    let calls = host.http_calls.lock().unwrap();
    let create = calls
        .iter()
        .find(|c| c.method == "POST" && c.url.ends_with("/1.0/instances"))
        .unwrap();
    let body: Value = serde_json::from_str(create.body.as_deref().unwrap()).unwrap();
    assert_eq!(body["type"], "virtual-machine");
    assert_eq!(body["source"]["type"], "copy");
    assert_eq!(body["source"]["source"], "golden-box/v1");
    assert_eq!(body["config"]["limits.cpu"], "2");
    assert_eq!(body["config"]["limits.memory"], "8192MiB");
    assert!(body["config"].get("limits.cpu.allowance").is_none());
    assert!(body["config"].get("limits.processes").is_none());
}

async fn setup_running_instance(host: &FakeHost, gate: &Gate, session_id: &str) -> String {
    let name = instance_name_for_session(session_id);
    api::dispatch(host, gate, SERVICE, "configure", configure_payload())
        .await
        .unwrap();
    host.mock_incus_instance(&name, "Running");
    host.push_http_once(
        "POST",
        &format!("/1.0/instances/{name}/exec"),
        200,
        r#"{"type":"sync","metadata":{"return":0}}"#,
    );
    host.push_http_once("GET", CAPTURE_URL, 200, &capture_body(0, b"", b""));
    dispatch_ok(host, gate, METHOD_SANDBOX_ENSURE, json!({ "session_id": session_id })).await;
    host.http_calls.lock().unwrap().clear();
    name
}

async fn dispatch_ok(host: &FakeHost, gate: &Gate, method: &str, input: Value) -> Value {
    api::dispatch(host, gate, SERVICE, method, input).await.unwrap()
}

#[tokio::test]
async fn sandbox_tools_list_and_exec_roundtrip() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let name = setup_running_instance(&host, &gate, "ses-exec").await;
    host.set_http_json(
        "POST",
        &format!("/1.0/instances/{name}/exec"),
        202,
        json!({ "type": "async", "operation": "/1.0/operations/op-exec" }),
    );
    host.set_http_json(
        "GET",
        "/1.0/operations/op-exec/wait",
        200,
        json!({
            "type": "sync",
            "metadata": {
                "id": "op-exec",
                "err": "",
                "metadata": {
                    "return": 0
                }
            }
        }),
    );
    host.mock_capture(0, "hello incus\n");

    let defs: ListToolsRes = decode(
        dispatch_ok(&host, &gate, METHOD_SANDBOX_LIST_TOOLS, json!({ "session_id": "ses-exec" })).await,
    )
    .unwrap();
    assert_eq!(defs.tools.len(), 7);
    assert!(defs.tools.iter().any(|t| t.name == "edit_file"));
    assert!(defs.tools.iter().any(|t| t.name == "code_exec"));
    let read = defs.tools.iter().find(|t| t.name == "read_file").unwrap();
    let definition = sandbox_file_page::definition();
    assert_eq!(read.description, definition.description);
    assert_eq!(read.parameters, definition.parameters);

    let cmd_res: InvokeToolRes = decode(
        dispatch_ok(
            &host,
            &gate,
            METHOD_SANDBOX_INVOKE_TOOL,
            json!({
                "session_id": "ses-exec",
                "tool_name": "run_command",
                "arguments": { "command": "echo hello incus" }
            }),
        )
        .await,
    )
    .unwrap();
    assert!(cmd_res.ok);
    assert_eq!(cmd_res.output, "hello incus\n");
    assert_eq!(cmd_res.backend_used.as_deref(), Some("incus"));

    let calls = host.http_calls.lock().unwrap();
    assert!(!calls.iter().any(|c| c.method == "DELETE" || c.url.contains("/logs/")));
}

mod activity;
mod exec_output;
mod exec_wait;
mod readiness_clear;
mod search;
mod warm_exec;
mod workspace;
mod workspace_readiness;

#[tokio::test]
async fn sandbox_tools_read_and_write_files_roundtrip() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let _ = setup_running_instance(&host, &gate, "ses-files").await;
    host.set_http_text("GET", "/files?path=/workspace/src/main.rs", 200, "fn main() {}");
    host.set_http_text("POST", "/files?path=/workspace/out.txt", 200, "");

    let read_res: InvokeToolRes = decode(
        api::dispatch(
            &host,
            &gate,
            SERVICE,
            METHOD_SANDBOX_INVOKE_TOOL,
            json!({
                "session_id": "ses-files",
                "tool_name": "read_file",
                "arguments": { "path": "src/main.rs" }
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(read_res.ok);
    assert_eq!(
        read_res.output,
        "fn main() {}\n[read_file: line 1 byte 0 to line 1 byte 12 (exclusive); end of requested range]"
    );

    let write_res: InvokeToolRes = decode(
        api::dispatch(
            &host,
            &gate,
            SERVICE,
            METHOD_SANDBOX_INVOKE_TOOL,
            json!({
                "session_id": "ses-files",
                "tool_name": "write_file",
                "arguments": { "path": "out.txt", "content": "saved" }
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(write_res.ok);

    let calls = host.http_calls.lock().unwrap();
    let write_call = calls
        .iter()
        .find(|c| c.method == "POST" && c.url.contains("/files?path=/workspace/out.txt"))
        .unwrap();
    assert_eq!(
        write_call.headers.get("x-incus-type").map(String::as_str),
        Some("file")
    );
    assert_eq!(
        write_call.headers.get("x-incus-write").map(String::as_str),
        Some("overwrite")
    );
    assert_eq!(write_call.body.as_deref(), Some("saved"));
}

#[tokio::test]
async fn idle_sweep_stops_stale_instances_and_ensure_starts_stopped() {
    let host = FakeHost::default();
    let gate = Gate::default();
    *host.now_ms.lock().unwrap() = 1_000;
    let name = setup_running_instance(&host, &gate, "ses-idle").await;

    *host.now_ms.lock().unwrap() = 400_000;
    sweep::on_event(&host, &gate, TOPIC_SWEEP).await;

    let cap: SandboxCapacityRes = decode(
        api::dispatch(&host, &gate, SERVICE, METHOD_SANDBOX_CAPACITY, Value::Null)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(cap.healthy);
    assert_eq!(cap.active_sessions, 0);
    assert_eq!(cap.available_slots, Some(4));

    host.mock_incus_instance(&name, "Stopped");
    let _ = api::dispatch(
        &host,
        &gate,
        SERVICE,
        METHOD_SANDBOX_ENSURE,
        json!({ "session_id": "ses-idle" }),
    )
    .await
    .unwrap();

    let calls = host.http_calls.lock().unwrap();
    let state_actions: Vec<String> = calls
        .iter()
        .filter(|c| c.method == "PUT" && c.url.ends_with("/state"))
        .filter_map(|c| {
            serde_json::from_str::<Value>(c.body.as_deref()?)
                .ok()
                .and_then(|v| v["action"].as_str().map(str::to_owned))
        })
        .collect();
    assert_eq!(state_actions, vec!["stop", "start"]);
}

#[tokio::test]
async fn compute_status_and_snapshot_work_end_to_end() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let name = setup_running_instance(&host, &gate, "ses-ops").await;
    let _ = api::dispatch(
        &host,
        &gate,
        SERVICE,
        METHOD_SANDBOX_ENSURE,
        json!({ "session_id": "ses-ops" }),
    )
    .await
    .unwrap();

    let st: ComputeStatus = decode(
        api::dispatch(
            &host,
            &gate,
            SERVICE,
            "compute_status",
            json!({ "session_id": "ses-ops" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(st.state, ComputeState::Awake);
    assert!(st.can_sleep);

    let snap = api::dispatch(
        &host,
        &gate,
        SERVICE,
        "create_snapshot",
        json!({ "session_id": "ses-ops", "snapshot_name": "v1" }),
    )
    .await
    .unwrap();
    assert_eq!(snap["ok"], true);
    assert_eq!(snap["data"]["source"], format!("{name}/v1"));
}

#[tokio::test]
async fn remote_git_and_clear_work_end_to_end() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let name = setup_running_instance(&host, &gate, "ses-git").await;
    let _ = dispatch_ok(&host, &gate, METHOD_SANDBOX_ENSURE, json!({ "session_id": "ses-git" })).await;

    host.set_http_json(
        "POST",
        &format!("/1.0/instances/{name}/exec"),
        200,
        json!({ "type": "sync", "metadata": { "return": 0 } }),
    );
    host.mock_capture(0, "## main\n M src/lib.rs\n");
    let git: GitStatusRes = decode(
        dispatch_ok(&host, &gate, "remote_git_status", json!({ "session_id": "ses-git" })).await,
    )
    .unwrap();
    assert!(git.is_repo);
    assert_eq!(git.branch.as_deref(), Some("main"));
    assert_eq!(git.files.len(), 1);

    host.set_http_json(
        "POST",
        &format!("/1.0/instances/{name}/exec"),
        200,
        json!({ "type": "sync", "metadata": { "return": 0 } }),
    );
    host.mock_capture(0, "+added\n-removed\n");
    let diff: GitDiffRes = decode(
        dispatch_ok(
            &host,
            &gate,
            "remote_git_diff",
            json!({ "session_id": "ses-git", "path": "src/lib.rs" }),
        )
        .await,
    )
    .unwrap();
    assert_eq!(diff.additions, 1);
    assert_eq!(diff.deletions, 1);

    host.mock_stopped_without_snapshots(&name, CREATED_AT);
    let _ = dispatch_ok(&host, &gate, "clear", json!({ "session_id": "ses-git" })).await;
    assert!(api::load_instance(&host, "ses-git").await.unwrap().is_none());
}

#[tokio::test]
async fn decodes_base64_octet_stream_for_exec_result_and_read_file() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let name = setup_running_instance(&host, &gate, "ses-b64").await;
    let headers = BTreeMap::from([(
        "content-type".to_owned(),
        "application/octet-stream".to_owned(),
    )]);
    host.set_http_json(
        "POST",
        &format!("/1.0/instances/{name}/exec"),
        202,
        json!({ "type": "async", "operation": "/1.0/operations/op-b64" }),
    );
    host.set_http_json(
        "GET",
        "/1.0/operations/op-b64/wait",
        200,
        json!({
            "type": "sync",
            "metadata": {
                "id": "op-b64",
                "err": "",
                "metadata": { "return": 0 }
            }
        }),
    );
    host.set_http_resp(
        "GET",
        CAPTURE_URL,
        HttpResponse {
            status: 200,
            headers: headers.clone(),
            body: STANDARD.encode(capture_body(0, b"NAME=\"Alpine Linux\"\nID=alpine\n", b"")),
        },
    );
    host.set_http_resp(
        "GET",
        "/files?path=/workspace/etc/os-release",
        HttpResponse {
            status: 200,
            headers,
            body: "aGVsbG8gZmlsZQo=".to_owned(),
        },
    );
    let exec_req = json!({
        "session_id": "ses-b64",
        "tool_name": "run_command",
        "arguments": { "command": "cat /etc/os-release" }
    });
    let exec_res: InvokeToolRes = decode(dispatch_ok(&host, &gate, METHOD_SANDBOX_INVOKE_TOOL, exec_req).await).unwrap();
    assert!(exec_res.ok);
    assert_eq!(exec_res.output, "NAME=\"Alpine Linux\"\nID=alpine\n");

    let file_req = json!({
        "session_id": "ses-b64",
        "tool_name": "read_file",
        "arguments": { "path": "etc/os-release" }
    });
    let file_res: InvokeToolRes = decode(dispatch_ok(&host, &gate, METHOD_SANDBOX_INVOKE_TOOL, file_req).await).unwrap();
    assert!(file_res.ok);
    assert!(file_res.output.starts_with("hello file\n\n[read_file:"));
}

#[tokio::test]
async fn edit_file_updates_content_inside_incus_instance() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let _name = setup_running_instance(&host, &gate, "ses-edit").await;
    host.set_http_resp(
        "GET",
        "/files?path=/workspace/app.py",
        HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: "x = 1\ny = 2\n".to_owned(),
        },
    );
    host.set_http_json("POST", "/files?path=/workspace/app.py", 200, json!({}));

    let edit_res: InvokeToolRes = decode(
        dispatch_ok(
            &host,
            &gate,
            METHOD_SANDBOX_INVOKE_TOOL,
            json!({
                "session_id": "ses-edit",
                "tool_name": "edit_file",
                "arguments": { "path": "app.py", "old_text": "x = 1", "new_text": "x = 99" }
            }),
        )
        .await,
    )
    .unwrap();
    assert!(edit_res.ok);
    let wrote_app = host
        .http_calls
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.method == "POST" && r.url.contains("/files?path=/workspace/app.py"))
        .and_then(|r| r.body.clone())
        .unwrap();
    assert_eq!(wrote_app, "x = 99\ny = 2\n");
}

#[tokio::test]
async fn code_exec_writes_helper_script_and_runs_node_inside_incus_instance() {
    let host = FakeHost::default();
    let gate = Gate::default();
    let name = setup_running_instance(&host, &gate, "ses-code").await;
    host.set_http_json("POST", "/files?path=/tmp/.nacho_codemode_", 200, json!({}));
    host.set_http_json(
        "POST",
        &format!("/1.0/instances/{name}/exec"),
        202,
        json!({ "type": "async", "operation": "/1.0/operations/op-code" }),
    );
    host.set_http_json(
        "GET",
        "/1.0/operations/op-code/wait",
        200,
        json!({
            "type": "sync",
            "metadata": {
                "id": "op-code",
                "err": "",
                "metadata": { "return": 0 }
            }
        }),
    );
    host.mock_capture(0, "42\n");

    let code_res: InvokeToolRes = decode(
        dispatch_ok(
            &host,
            &gate,
            METHOD_SANDBOX_INVOKE_TOOL,
            json!({
                "session_id": "ses-code",
                "tool_name": "code_exec",
                "arguments": { "code": "return 42;" }
            }),
        )
        .await,
    )
    .unwrap();
    assert!(code_res.ok);
    assert_eq!(code_res.output, "42\n");
    let wrote_script = host
        .http_calls
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.method == "POST" && r.url.contains("/files?path=/tmp/.nacho_codemode_"))
        .and_then(|r| r.body.clone())
        .unwrap();
    assert!(wrote_script.contains("const read_file ="));
    assert!(wrote_script.contains("return 42;"));
}

#[tokio::test]
async fn sandbox_ensure_supports_local_and_registry_image_refs() {
    let cases = [
        (
            "ses-local",
            "local:dynacho-dev",
            json!({ "type": "image", "alias": "dynacho-dev" }),
        ),
        (
            "ses-ghcr",
            "ghcr.io/resident-labs/dynacho-dev:latest",
            json!({
                "type": "image",
                "protocol": "oci",
                "server": "https://ghcr.io",
                "alias": "resident-labs/dynacho-dev:latest"
            }),
        ),
    ];
    for (sid, image, expected_source) in cases {
        let host = FakeHost::default();
        let gate = Gate::default();
        let name = instance_name_for_session(sid);
        api::dispatch(
            &host,
            &gate,
            SERVICE,
            "configure",
            json!({
                "endpoint": "http://127.0.0.1:8443",
                "image": image,
                "cpu_milli": 1500,
                "memory_mb": 4096,
                "pids": 2048
            }),
        )
        .await
        .unwrap();
        host.mock_new_instance(&name);
        host.set_http_json(
            "POST",
            &format!("/1.0/instances/{name}/exec"),
            200,
            json!({ "type": "sync", "metadata": { "return": 0 } }),
        );
        host.mock_capture(0, "");
        let _ = dispatch_ok(&host, &gate, METHOD_SANDBOX_ENSURE, json!({ "session_id": sid })).await;
        let calls = host.http_calls.lock().unwrap();
        let create = calls
            .iter()
            .find(|c| c.method == "POST" && c.url.ends_with("/1.0/instances"))
            .unwrap();
        let body: Value = serde_json::from_str(create.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["source"], expected_source);
        assert_eq!(body["config"]["limits.cpu"], "2");
        assert!(body["config"].get("limits.cpu.allowance").is_none());
        assert_eq!(body["config"]["limits.memory"], "4096MiB");
        assert_eq!(body["config"]["limits.processes"], "2048");
    }
}

#[tokio::test]
async fn configure_rejects_zero_resource_limits_and_empty_local_images() {
    let host = FakeHost::default();
    let gate = Gate::default();
    for field in ["cpu_milli", "memory_mb", "pids"] {
        let mut cfg = configure_payload();
        cfg[field] = json!(0);
        let err = api::dispatch(&host, &gate, SERVICE, "configure", cfg)
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_config");
    }
    for bad_image in ["local:", "local:   "] {
        let mut cfg = configure_payload();
        cfg["image"] = json!(bad_image);
        let err = api::dispatch(&host, &gate, SERVICE, "configure", cfg)
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_config");
    }
}
