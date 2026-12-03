#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::http::{HttpRequest, HttpResponse};
use nacho_contracts::projects::{GitDiffRes, GitStatusRes};
use nacho_contracts::runtime::{
    ComputeState, ComputeStatus, METHOD_SANDBOX_CAPACITY, METHOD_SANDBOX_ENSURE,
    METHOD_SANDBOX_INVOKE_TOOL, METHOD_SANDBOX_LIST_TOOLS, RegisterRuntimeReq, RuntimeReadiness,
    SandboxCapacityRes, SandboxEnsureRes,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvPutReq};
use nacho_contracts::tools::{InvokeToolRes, ListToolsRes};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Gate, Host, HostError, HostFuture, decode};
use crate::manifest::{SERVICE, TOPIC_SWEEP};
use crate::sweep;

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
    http_calls: Mutex<Vec<HttpRequest>>,
    http_replies: Mutex<BTreeMap<(String, String), HttpResponse>>,
    registered: Mutex<Vec<RegisterRuntimeReq>>,
    now_ms: Mutex<u64>,
}

impl FakeHost {
    fn set_http(&self, method: &str, url_suffix: &str, status: u16, body: Value) {
        self.http_replies.lock().unwrap().insert(
            (method.to_owned(), url_suffix.to_owned()),
            HttpResponse {
                status,
                headers: BTreeMap::new(),
                body: body.to_string(),
            },
        );
    }

    fn handle_http(&self, input: Value) -> Result<Value, HostError> {
        let req: HttpRequest = decode(input)?;
        self.http_calls.lock().unwrap().push(req.clone());
        let replies = self.http_replies.lock().unwrap();
        let resp = replies
            .iter()
            .find(|((m, suffix), _)| m == &req.method && req.url.ends_with(suffix))
            .map(|(_, resp)| resp.clone())
            .unwrap_or(HttpResponse {
                status: 200,
                headers: BTreeMap::new(),
                body: "{}".to_owned(),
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
                self.store.lock().unwrap().insert((req.namespace, req.key), req.value);
                Ok(Value::Null)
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
            _ => Err(HostError::new("unknown", format!("{service}.{method}"))),
        };
        Box::pin(async move { res })
    }

    fn emit<'a>(&'a self, _topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }

    fn log(&self, _level: &str, _message: &str) {}

    fn now_ms(&self) -> u64 {
        *self.now_ms.lock().unwrap()
    }
}

fn run<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(fut)
}

fn call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    let gate = Gate::default();
    run(api::dispatch(host, &gate, SERVICE, method, input))
}

fn configure_host(host: &FakeHost) {
    call(
        host,
        "configure",
        json!({
            "api_key": "boat_secret_key",
            "instance_type": "default",
            "idle_sleep_secs": 600,
            "ttl_secs": 3600,
            "max_concurrent": 3
        }),
    )
    .expect("configure");
}

#[test]
fn mount_unconfigured_registers_needs_auth_and_configure_marks_ready() {
    let host = FakeHost::default();
    run(api::mount(&host)).unwrap();
    assert_eq!(
        host.registered.lock().unwrap().last().unwrap().target.readiness,
        RuntimeReadiness::NeedsAuth
    );
    configure_host(&host);
    assert_eq!(
        host.registered.lock().unwrap().last().unwrap().target.readiness,
        RuntimeReadiness::Ready
    );
}

#[test]
fn sandbox_ensure_creates_resumes_and_tracks_capacity() {
    let host = FakeHost::default();
    configure_host(&host);
    host.set_http("POST", "/sandboxes", 200, json!({ "id": "bx_1", "status": "ready" }));
    host.set_http("GET", "/sandboxes/bx_1", 200, json!({ "id": "bx_1", "status": "stopped" }));

    let created: SandboxEnsureRes =
        decode(call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-1" })).unwrap()).unwrap();
    assert_eq!(created.runtime_id, "boat");
    assert!(created.ready);
    assert!(created.detail.as_deref().unwrap_or("").contains("bx_1"));

    let cap: SandboxCapacityRes =
        decode(call(&host, METHOD_SANDBOX_CAPACITY, Value::Null).unwrap()).unwrap();
    assert_eq!(
        cap,
        SandboxCapacityRes {
            available_slots: Some(2),
            active_sessions: 1,
            healthy: true,
        }
    );

    let _ = call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-1" })).unwrap();
    assert!(
        host.http_calls
            .lock()
            .unwrap()
            .iter()
            .any(|req| req.method == "POST" && req.url.ends_with("/sandboxes/bx_1/resume"))
    );
}

#[test]
fn sandbox_tools_exec_and_file_ops_keep_credentials_in_auth_header_only() {
    let host = FakeHost::default();
    configure_host(&host);
    host.set_http("POST", "/sandboxes", 200, json!({ "id": "bx_2", "status": "ready" }));
    host.set_http("GET", "/sandboxes/bx_2", 200, json!({ "id": "bx_2", "status": "running" }));
    host.set_http(
        "POST",
        "/sandboxes/bx_2/commands",
        200,
        json!({ "exitCode": 0, "stdout": "hello\n", "stderr": "" }),
    );
    host.set_http(
        "GET",
        "/sandboxes/bx_2/files?path=/home/user/workspace/a.txt",
        200,
        json!({ "content": "one\r\nabc\r\nthree" }),
    );

    let listed: ListToolsRes =
        decode(call(&host, METHOD_SANDBOX_LIST_TOOLS, json!({ "session_id": "s-2" })).unwrap())
            .unwrap();
    assert!(listed.tools.iter().any(|t| t.name == "run_command"));

    let cmd_res: InvokeToolRes = decode(
        call(
            &host,
            METHOD_SANDBOX_INVOKE_TOOL,
            json!({
                "session_id": "s-2",
                "tool_name": "run_command",
                "arguments": { "command": "echo hello" }
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(cmd_res.ok);
    assert_eq!(cmd_res.output, "hello\n");

    let read_res: InvokeToolRes = decode(
        call(
            &host,
            METHOD_SANDBOX_INVOKE_TOOL,
            json!({
                "session_id": "s-2",
                "tool_name": "read_file",
                "arguments": { "path": "a.txt", "start_line": 2, "end_line": 2, "start_byte": 1 }
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(read_res.ok);
    assert_eq!(
        read_res.output,
        "bc\r\n\n[read_file: line 2 byte 1 to line 2 byte 5 (exclusive); end of requested range]"
    );

    for req in host.http_calls.lock().unwrap().iter() {
        assert_eq!(
            req.headers.get("authorization").map(String::as_str),
            Some("Bearer boat_secret_key")
        );
        assert!(
            !req.body.as_deref().unwrap_or("").contains("boat_secret_key"),
            "API key must never appear in request body"
        );
    }
}

#[test]
fn read_file_registers_the_paged_definition_and_treats_an_empty_file_as_eof() {
    let host = FakeHost::default();
    configure_host(&host);
    host.set_http(
        "POST", "/sandboxes", 200, json!({ "id": "bx_empty", "status": "ready" }),
    );
    host.set_http(
        "GET", "/sandboxes/bx_empty", 200, json!({ "id": "bx_empty", "status": "running" }),
    );
    host.set_http(
        "GET", "/sandboxes/bx_empty/files?path=/home/user/workspace/empty", 200, json!({ "content": "" }),
    );

    let listed: ListToolsRes =
        decode(call(&host, METHOD_SANDBOX_LIST_TOOLS, json!({ "session_id": "s-empty" })).unwrap())
            .unwrap();
    let read = listed.tools.iter().find(|t| t.name == "read_file").unwrap();
    let definition = sandbox_file_page::definition();
    assert_eq!(read.description, definition.description);
    assert_eq!(read.parameters, definition.parameters);

    let read: InvokeToolRes = decode(
        call(
            &host,
            METHOD_SANDBOX_INVOKE_TOOL,
            json!({ "session_id": "s-empty", "tool_name": "read_file", "arguments": { "path": "empty" } }),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(read.ok);
    assert_eq!(
        read.output,
        "[read_file: no bytes returned; end of requested range]"
    );
}

#[test]
fn compute_status_sleep_clear_git_and_idle_sweep_work() {
    let host = FakeHost::default();
    *host.now_ms.lock().unwrap() = 1_000;
    configure_host(&host);
    host.set_http("POST", "/sandboxes", 200, json!({ "id": "bx_3", "status": "ready" }));
    host.set_http("GET", "/sandboxes/bx_3", 200, json!({ "id": "bx_3", "status": "running" }));
    host.set_http(
        "POST",
        "/sandboxes/bx_3/commands",
        200,
        json!({ "exitCode": 0, "stdout": "## main\n M src/lib.rs\n", "stderr": "" }),
    );

    let _ = call(&host, METHOD_SANDBOX_ENSURE, json!({ "session_id": "s-3" })).unwrap();
    let status: ComputeStatus =
        decode(call(&host, "compute_status", json!({ "session_id": "s-3" })).unwrap()).unwrap();
    assert_eq!(status.state, ComputeState::Awake);
    assert!(status.can_sleep);

    let git: GitStatusRes =
        decode(call(&host, "remote_git_status", json!({ "session_id": "s-3" })).unwrap()).unwrap();
    assert!(git.is_repo);
    assert_eq!(git.branch.as_deref(), Some("main"));
    assert_eq!(git.files.len(), 1);

    let diff: GitDiffRes =
        decode(call(&host, "remote_git_diff", json!({ "session_id": "s-3" })).unwrap()).unwrap();
    assert!(!diff.lines.is_empty());

    *host.now_ms.lock().unwrap() = 700_000;
    let gate = Gate::default();
    run(sweep::on_event(&host, &gate, TOPIC_SWEEP));
    assert!(
        host.http_calls
            .lock()
            .unwrap()
            .iter()
            .any(|req| req.method == "POST" && req.url.ends_with("/sandboxes/bx_3/stop"))
    );

    let _ = call(&host, "clear", json!({ "session_id": "s-3" })).unwrap();
    assert!(
        host.http_calls
            .lock()
            .unwrap()
            .iter()
            .any(|req| req.method == "DELETE" && req.url.ends_with("/sandboxes/bx_3"))
    );
}

#[test]
fn direct_run_turn_returns_unsupported_direct_turn_in_v1() {
    let host = FakeHost::default();
    let err = call(&host, "run_turn", json!({})).expect_err("unsupported");
    assert_eq!(err.code, "unsupported_direct_turn");
}
