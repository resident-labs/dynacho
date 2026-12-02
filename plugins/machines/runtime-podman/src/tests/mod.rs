#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod ship;

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use nacho_contracts::agent::TurnRes;
use dyna_compute_hosts_contracts::{HostExecReq, HostExecRes, HostReservation, ReserveHostReq};
use nacho_contracts::http::{HttpRequest, HttpResponse, HttpStreamReq};
use nacho_contracts::projects::{
    GitChangedFile, GitDiffRes, GitStatusRes, ListSessionProjectsRes, LocalFileEntry, LocalFsListRes,
    LocalFsReadReq, LocalFsReadRes, LocalFsWriteReq, ProjectInfo, SessionProjectRes, ShellRunReq,
    ShellRunRes,
};
use nacho_contracts::runtime::{ComputeState, ComputeStatus, PullChangesRes};
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvPutReq};
use nacho_contracts::topics;
use nacho_contracts::ui::{DiffLine, DiffLineKind};
use serde_json::{Value, json};

mod attachments;
mod box_bridge;
mod cancel;
mod image_drift;
mod launch;
mod replaced;
mod sandbox;
mod session_ops;
mod stats;
mod sync_logs;

use crate::api;
use crate::host::{Gate, Host, HostError, HostFuture};
use crate::manifest::{ID, SERVICE};
use crate::native::RuntimePodmanNativePlugin;
use crate::podman;
use crate::tunnel;

const SAME_IMAGE: &str = "sha256:img";

#[derive(Default)]
struct FakeHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
    exec_calls: Mutex<Vec<HostExecReq>>,
    shell_calls: Mutex<Vec<ShellRunReq>>,
    http_calls: Mutex<Vec<HttpRequest>>,
    stream_calls: Mutex<Vec<HttpStreamReq>>,
    reservations: Mutex<BTreeMap<String, HostReservation>>,
    reserve_ttls: Mutex<Vec<Option<u64>>>,
    renewed: Mutex<Vec<String>>,
    released: Mutex<Vec<String>>,
    appended_events: Mutex<Vec<Value>>,
    container_running: Mutex<bool>,
    fail_first_run_125: Mutex<bool>,
    fail_token: Mutex<bool>,
    fail_status_count: Mutex<usize>,
    fail_forward: Mutex<bool>,
    inspect_override: Mutex<Option<String>>,
    forward_opens: Mutex<Vec<dyna_compute_hosts_contracts::ForwardOpenReq>>,
    forward_closes: Mutex<Vec<String>>,
    reserve_host_override: Mutex<Option<String>>,
    emitted_topics: Mutex<Vec<String>>,
    session_project: Mutex<Option<ProjectInfo>>,
    default_project: Mutex<Option<ProjectInfo>>,
    local_files: Mutex<BTreeMap<String, String>>,
    remote_git_status: Mutex<GitStatusRes>,
    remote_git_diff: Mutex<GitDiffRes>,
    remote_files: Mutex<BTreeMap<String, String>>,
    record_on_reserve: Mutex<Option<(String, Value)>>,
    box_unreachable: Mutex<bool>,
    box_http_replies: Mutex<BTreeMap<String, (u16, String)>>,
    cancel_status: Mutex<Option<u16>>,
    disable_reply: Mutex<Option<(String, u16, String)>>,
    fail_mkdir: Mutex<bool>,
    fail_remote_write: Mutex<Option<String>>,
    git_ls_files: Mutex<String>,
    logs: Mutex<Vec<String>>,
    container_stopped: Mutex<bool>,
    container_image: Mutex<Option<String>>,
    image_missing: Mutex<bool>,
    clock_ms: Mutex<Option<u64>>,
    stats_output: Mutex<String>,
    du_output: Mutex<String>,
    host_unavailable: Mutex<bool>,
    file_store_resolved: Mutex<BTreeMap<String, Value>>,
    file_store_bytes: Mutex<BTreeMap<String, Value>>,
    spawned_stats: Mutex<Vec<(api::BoxRecord, String)>>,
    compute_hosts: Mutex<Vec<dyna_compute_hosts_contracts::ComputeHost>>,
    customizer_reply: Mutex<Option<Value>>,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_delete") => self.kv_delete(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (services::RUNTIMES, "register" | "unregister") => Ok(Value::Null),
            (dyna_compute_hosts_contracts::COMPUTE_HOSTS, _) => {
                self.handle_compute_hosts(method, input)
            }
            (services::SHELL_LOCAL, "run") => self.shell_run(input),
            (services::HTTP, "request") => self.http_request(input),
            (services::HTTP, "request_stream") => self.http_stream(input),
            (services::SESSION, "append_event") => {
                self.appended_events.lock().unwrap().push(input);
                Ok(Value::Null)
            }
            (services::SESSION, "get_events") => Ok(json!({ "events": [] })),
            (services::PROJECTS, "get_session_project") => self.get_session_project(input),
            (services::PROJECTS, "list_session_projects") => self.list_session_projects(),
            (services::FS_LOCAL, "list") => self.local_fs_list(),
            (services::FS_LOCAL, "read") => self.local_fs_read(input),
            (services::FS_LOCAL, "write") => self.local_fs_write(input),
            (services::FILE_STORE, "resolve_for_session") => {
                let id = input.get("id").and_then(Value::as_str).unwrap_or_default();
                self.file_store_resolved
                    .lock()
                    .unwrap()
                    .get(id)
                    .cloned()
                    .ok_or_else(|| HostError::new("not_found", format!("missing {id}")))
            }
            (services::FILE_STORE, "read_bytes") => {
                let id = input.get("id").and_then(Value::as_str).unwrap_or_default();
                self.file_store_bytes
                    .lock()
                    .unwrap()
                    .get(id)
                    .cloned()
                    .ok_or_else(|| HostError::new("not_found", format!("missing {id}")))
            }
            ("service.test_customizer", "customize") => Ok(self
                .customizer_reply
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| json!({}))),
            _ => Err(HostError::new("unknown", format!("{service}.{method}"))),
        }
    }

    fn handle_compute_hosts(&self, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            "list" => Ok(json!({ "hosts": *self.compute_hosts.lock().unwrap() })),
            "reserve" => self.reserve(input),
            "renew" => self.renew(input),
            "release" => self.release(input),
            "exec" => self.compute_exec(input),
            "forward_open" => self.forward_open(input),
            "forward_renew" => Ok(Value::Null),
            "forward_close" => {
                if let Some(id) = input.get("forward_id").and_then(Value::as_str) {
                    self.forward_closes.lock().unwrap().push(id.to_owned());
                }
                Ok(Value::Null)
            }
            _ => Err(HostError::new("unknown", format!("compute_hosts.{method}"))),
        }
    }

    fn kv_list(&self, input: Value) -> Result<Value, HostError> {
        let namespace = input
            .get("namespace")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let prefix = input
            .get("prefix")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let entries: Vec<Value> = self
            .store
            .lock()
            .unwrap()
            .iter()
            .filter(|((ns, key), _)| ns == namespace && key.starts_with(prefix))
            .map(|((_, key), value)| json!({ "key": key, "value": value }))
            .collect();
        Ok(json!({ "entries": entries }))
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input)?;
        let val = self
            .store
            .lock()
            .unwrap()
            .get(&(req.namespace, req.key))
            .cloned();
        Ok(json!({ "value": val }))
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let req: KvPutReq = decode(input)?;
        self.store
            .lock()
            .unwrap()
            .insert((req.namespace, req.key), req.value);
        Ok(Value::Null)
    }

    fn kv_delete(&self, input: Value) -> Result<Value, HostError> {
        let req: KvDeleteReq = decode(input)?;
        self.store
            .lock()
            .unwrap()
            .remove(&(req.namespace, req.key));
        Ok(Value::Null)
    }

    fn reserve(&self, input: Value) -> Result<Value, HostError> {
        let req: ReserveHostReq = decode(input)?;
        self.reserve_ttls.lock().unwrap().push(req.ttl_secs);
        if let Some((key, record)) = self.record_on_reserve.lock().unwrap().take() {
            self.store
                .lock()
                .unwrap()
                .insert(("runtime_podman".to_owned(), key), record);
        }
        let host_id = req
            .host_id
            .or_else(|| self.reserve_host_override.lock().unwrap().clone())
            .unwrap_or_else(|| "local".to_owned());
        let res = HostReservation {
            reservation_id: req.reservation_id.clone(),
            host_id,
            cpu_milli: req.cpu_milli,
            memory_mb: req.memory_mb,
            expires_at: 1_000 + req.ttl_secs.unwrap_or(300),
        };
        self.reservations
            .lock()
            .unwrap()
            .insert(req.reservation_id, res.clone());
        Ok(serde_json::to_value(res).expect("serialize"))
    }

    fn renew(&self, input: Value) -> Result<Value, HostError> {
        if let Some(id) = input.get("reservation_id").and_then(Value::as_str) {
            self.renewed.lock().unwrap().push(id.to_owned());
        }
        Ok(Value::Null)
    }

    fn release(&self, input: Value) -> Result<Value, HostError> {
        if let Some(id) = input.get("reservation_id").and_then(Value::as_str) {
            self.reservations.lock().unwrap().remove(id);
            self.released.lock().unwrap().push(id.to_owned());
        }
        Ok(Value::Null)
    }

    fn forward_open(&self, input: Value) -> Result<Value, HostError> {
        let req: dyna_compute_hosts_contracts::ForwardOpenReq = decode(input)?;
        self.forward_opens.lock().unwrap().push(req.clone());
        if *self.fail_forward.lock().unwrap() {
            return Err(HostError::new(
                "ssh_tunnel_failed",
                "failed to open SSH tunnel",
            ));
        }
        let dyna_compute_hosts_contracts::ForwardSpec::Tcp {
            remote_port,
            reverse_tcp,
        } = req.spec
        else {
            return Err(HostError::new("invalid_request", "expected tcp forward"));
        };
        let (local_port, reverse_ports) = if req.host_id == "local" {
            (remote_port, reverse_tcp)
        } else {
            let mut mapped = BTreeMap::new();
            for (idx, (k, _)) in reverse_tcp.into_iter().enumerate() {
                mapped.insert(k, 41_000_u16.saturating_add(idx as u16));
            }
            (39_000, mapped)
        };
        Ok(serde_json::to_value(dyna_compute_hosts_contracts::ForwardOpenRes {
            forward_id: req.forward_id,
            local_addr: Some(format!("127.0.0.1:{local_port}")),
            local_port: Some(local_port),
            reverse_ports,
            active: true,
            expires_at: None,
        })
        .unwrap())
    }

    fn compute_exec(&self, input: Value) -> Result<Value, HostError> {
        let req: HostExecReq = decode(input)?;
        let argv = req.argv.clone();
        self.exec_calls.lock().unwrap().push(req);
        if *self.host_unavailable.lock().unwrap() {
            return Err(HostError::new("host_unavailable", "host is unreachable"));
        }
        let res = match argv.first().map(String::as_str) {
            Some("podman") => self.podman_exec(&argv),
            Some("sh") => self.sh_exec(),
            _ => HostExecRes::default(),
        };
        Ok(serde_json::to_value(res).expect("serialize"))
    }

    fn podman_exec(&self, argv: &[String]) -> HostExecRes {
        if let Some(res) = self.configured_image_exec(argv) {
            return res;
        }
        match argv.get(1).map(String::as_str) {
            Some("inspect") => self.container_inspect(argv),
            Some("port") => HostExecRes {
                stdout: "127.0.0.1:41234\n".to_owned(),
                stderr: String::new(),
                exit_code: 0,
            },
            Some("stop") => {
                *self.container_running.lock().unwrap() = false;
                *self.container_stopped.lock().unwrap() = true;
                HostExecRes::default()
            }
            Some("rm") => {
                *self.container_running.lock().unwrap() = false;
                *self.container_stopped.lock().unwrap() = false;
                HostExecRes::default()
            }
            Some("stats") => HostExecRes {
                stdout: self.stats_output.lock().unwrap().clone(),
                stderr: String::new(),
                exit_code: 0,
            },
            Some("exec") if argv.iter().any(|arg| arg.as_str() == "du") => HostExecRes {
                stdout: self.du_output.lock().unwrap().clone(),
                stderr: String::new(),
                exit_code: 0,
            },
            _ => HostExecRes::default(),
        }
    }

    fn container_inspect(&self, argv: &[String]) -> HostExecRes {
        let overridden = self.inspect_override.lock().unwrap().take();
        let running = *self.container_running.lock().unwrap();
        let stopped = *self.container_stopped.lock().unwrap();
        let Some(status) = overridden.clone().or(match (running, stopped) {
            (true, _) => Some("running".to_owned()),
            (false, true) => Some("exited".to_owned()),
            (false, false) => None,
        }) else {
            return HostExecRes {
                stdout: String::new(),
                stderr: "no such container".to_owned(),
                exit_code: 125,
            };
        };
        let image = self
            .container_image
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| SAME_IMAGE.to_owned());
        let stdout = if argv.iter().any(|arg| arg == "{{.State.Status}} {{.Image}}") {
            format!("{status} {image}\n")
        } else {
            format!("{status}\n")
        };
        HostExecRes {
            stdout,
            stderr: String::new(),
            exit_code: 0,
        }
    }

    fn configured_image_exec(&self, argv: &[String]) -> Option<HostExecRes> {
        if argv.get(1).map(String::as_str) != Some("image") {
            return None;
        }
        Some(if *self.image_missing.lock().unwrap() {
            HostExecRes {
                stdout: String::new(),
                stderr: "no such image".to_owned(),
                exit_code: 125,
            }
        } else {
            HostExecRes {
                stdout: format!("{SAME_IMAGE}\n"),
                stderr: String::new(),
                exit_code: 0,
            }
        })
    }

    fn sh_exec(&self) -> HostExecRes {
        let mut fail_once = self.fail_first_run_125.lock().unwrap();
        if *fail_once {
            *fail_once = false;
            HostExecRes {
                stdout: String::new(),
                stderr: "Error: container name is in use by removing container".to_owned(),
                exit_code: 125,
            }
        } else {
            *self.container_running.lock().unwrap() = true;
            *self.container_stopped.lock().unwrap() = false;
            HostExecRes {
                stdout: "cid123\n".to_owned(),
                stderr: String::new(),
                exit_code: 0,
            }
        }
    }

    fn shell_run(&self, input: Value) -> Result<Value, HostError> {
        let req: ShellRunReq = decode(input)?;
        let cmd = req.command.clone();
        self.shell_calls.lock().unwrap().push(req);
        let res = if cmd.contains("/dev/urandom") {
            if *self.fail_token.lock().unwrap() {
                ShellRunRes {
                    stdout: String::new(),
                    stderr: "permission denied".to_owned(),
                    exit_code: 1,
                }
            } else {
                ShellRunRes {
                    stdout: "0123456789abcdef0123456789abcdef0123456789abcdef\n".to_owned(),
                    stderr: String::new(),
                    exit_code: 0,
                }
            }
        } else if cmd.contains("git ls-files") {
            ShellRunRes {
                stdout: self.git_ls_files.lock().unwrap().clone(),
                stderr: String::new(),
                exit_code: 0,
            }
        } else {
            ShellRunRes {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            }
        };
        Ok(serde_json::to_value(res).expect("serialize"))
    }

    fn http_request(&self, input: Value) -> Result<Value, HostError> {
        let req: HttpRequest = decode(input)?;
        if *self.box_unreachable.lock().unwrap() {
            return Err(HostError::new("http", "error sending request"));
        }
        let url = req.url.clone();
        let req_body = req.body.clone();
        self.http_calls.lock().unwrap().push(req);
        if url.ends_with("/status") && !url.contains("/service/") {
            let mut fails = self.fail_status_count.lock().unwrap();
            let status = if *fails > 0 {
                *fails -= 1;
                503
            } else {
                200
            };
            return Ok(serde_json::to_value(HttpResponse {
                status,
                headers: BTreeMap::new(),
                body: json!({}).to_string(),
            })
            .expect("serialize"));
        }
        let (status, body) = self
            .box_http_reply(&url)
            .unwrap_or_else(|| self.mock_box_http(&url, req_body.as_deref()));
        Ok(serde_json::to_value(HttpResponse {
            status,
            headers: BTreeMap::new(),
            body,
        })
        .expect("serialize"))
    }

    fn box_http_reply(&self, url: &str) -> Option<(u16, String)> {
        self.box_http_replies
            .lock()
            .unwrap()
            .iter()
            .find_map(|(suffix, reply)| url.ends_with(suffix).then(|| reply.clone()))
    }

    fn mock_box_http(&self, url: &str, req_body: Option<&str>) -> (u16, String) {
        if url.ends_with("/service/service.loop/cancel_turn")
            && let Some(status) = *self.cancel_status.lock().unwrap()
        {
            return (status, "boom".to_owned());
        }
        let disable = self.disable_reply.lock().unwrap().clone();
        if url.ends_with("/service/service.kernel_control/disable_plugin")
            && let Some((plugin_id, status, body)) = disable
            && req_body.is_some_and(|body| body.contains(&format!("\"plugin_id\":\"{plugin_id}\"")))
        {
            return (status, body);
        }
        if url.ends_with("/service/service.shell_local/run") {
            let exit_code = i32::from(*self.fail_mkdir.lock().unwrap());
            let body = json!({ "stdout": "", "stderr": "", "exit_code": exit_code }).to_string();
            return (200, body);
        }
        if url.ends_with("/service/service.projects/add") {
            let body = json!({ "id": "proj-ws", "name": "workspace", "root_path": "/box/workspace" })
                .to_string();
            return (200, body);
        }
        if url.ends_with("/events") {
            let body = json!({
                "events": [
                    { "seq": 1, "session_id": "s1", "kind": "assistant_message", "payload": { "content": "hi" } }
                ]
            })
            .to_string();
            return (200, body);
        }
        if url.ends_with("/service/service.git_local/status") {
            let status = self.remote_git_status.lock().unwrap().clone();
            return (200, serde_json::to_string(&status).expect("serialize"));
        }
        if url.ends_with("/service/service.git_local/diff") {
            let diff = self.remote_git_diff.lock().unwrap().clone();
            return (200, serde_json::to_string(&diff).expect("serialize"));
        }
        if url.ends_with("/service/service.fs_local/list") {
            return (200, self.mock_remote_fs_list());
        }
        if url.ends_with("/service/service.fs_local/read") {
            return self.mock_remote_fs_read(req_body);
        }
        if url.ends_with("/service/service.fs_local/write") {
            return self.mock_remote_fs_write(req_body);
        }
        (200, json!({}).to_string())
    }

    fn mock_remote_fs_list(&self) -> String {
        let entries = self
            .remote_files
            .lock()
            .unwrap()
            .iter()
            .map(|(path, content)| LocalFileEntry {
                path: path.clone(),
                size_bytes: content.len() as u64,
                is_dir: false,
            })
            .collect();
        serde_json::to_string(&LocalFsListRes { entries }).expect("serialize")
    }

    fn mock_remote_fs_read(&self, req_body: Option<&str>) -> (u16, String) {
        let req: LocalFsReadReq =
            serde_json::from_str(req_body.unwrap_or("{}")).expect("read req");
        match self.remote_files.lock().unwrap().get(&req.path).cloned() {
            Some(content) => {
                let total_lines = content.lines().count() as u32;
                let res = LocalFsReadRes {
                    content,
                    total_lines,
                };
                (200, serde_json::to_string(&res).expect("serialize"))
            }
            None => (404, json!({ "error": "not found" }).to_string()),
        }
    }

    fn mock_remote_fs_write(&self, req_body: Option<&str>) -> (u16, String) {
        let req: LocalFsWriteReq =
            serde_json::from_str(req_body.unwrap_or("{}")).expect("write req");
        if self.fail_remote_write.lock().unwrap().as_deref() == Some(req.path.as_str()) {
            return (500, json!({ "error": "disk full" }).to_string());
        }
        self.remote_files
            .lock()
            .unwrap()
            .insert(req.path, req.content);
        (200, json!({ "ok": true }).to_string())
    }

    fn get_session_project(&self, input: Value) -> Result<Value, HostError> {
        let session_id = input
            .get("session_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let project = self
            .session_project
            .lock()
            .unwrap()
            .clone()
            .or_else(|| self.default_project.lock().unwrap().clone());
        Ok(
            serde_json::to_value(SessionProjectRes {
                session_id,
                project,
            })
            .expect("serialize"),
        )
    }

    fn list_session_projects(&self) -> Result<Value, HostError> {
        let assignments = match self.session_project.lock().unwrap().clone() {
            Some(project) => self
                .store
                .lock()
                .unwrap()
                .keys()
                .filter_map(|(_, key)| key.strip_prefix("box:"))
                .map(|session| (session.to_owned(), project.id.clone()))
                .collect(),
            None => BTreeMap::new(),
        };
        Ok(serde_json::to_value(ListSessionProjectsRes { assignments }).expect("serialize"))
    }

    fn local_fs_list(&self) -> Result<Value, HostError> {
        let entries = self
            .local_files
            .lock()
            .unwrap()
            .iter()
            .map(|(path, content)| LocalFileEntry {
                path: path.clone(),
                size_bytes: content.len() as u64,
                is_dir: false,
            })
            .collect();
        Ok(serde_json::to_value(LocalFsListRes { entries }).expect("serialize"))
    }

    fn local_fs_read(&self, input: Value) -> Result<Value, HostError> {
        let req: LocalFsReadReq = decode(input)?;
        let content = self
            .local_files
            .lock()
            .unwrap()
            .get(&req.path)
            .cloned()
            .ok_or_else(|| HostError::new("not_found", req.path))?;
        let total_lines = content.lines().count() as u32;
        Ok(serde_json::to_value(LocalFsReadRes {
            content,
            total_lines,
        })
        .expect("serialize"))
    }

    fn local_fs_write(&self, input: Value) -> Result<Value, HostError> {
        let req: LocalFsWriteReq = decode(input)?;
        self.local_files
            .lock()
            .unwrap()
            .insert(req.path, req.content);
        Ok(json!({ "ok": true }))
    }

    fn http_stream(&self, input: Value) -> Result<Value, HostError> {
        let req: HttpStreamReq = decode(input)?;
        let sid = req.session_id.clone();
        self.stream_calls.lock().unwrap().push(req);
        let done = json!({
            "type": "done",
            "turn": {
                "session_id": sid,
                "turn_id": 1,
                "step": 1,
                "phase": { "phase": "completed", "answer": "all good" },
                "steps_executed": 1
            }
        });
        Ok(serde_json::to_value(HttpResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: format!("data: {done}\n\n"),
        })
        .expect("serialize"))
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let result = self.handle(service, method, input);
        Box::pin(async move { result })
    }

    fn emit<'a>(&'a self, topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.emitted_topics.lock().unwrap().push(topic.to_owned());
        Box::pin(async { Ok(()) })
    }

    fn log(&self, level: &str, message: &str) {
        self.logs.lock().unwrap().push(format!("{level}:{message}"));
    }

    fn spawn_box_stats(&self, record: api::BoxRecord, key: String) -> bool {
        self.spawned_stats.lock().unwrap().push((record, key));
        true
    }

    fn now_ms(&self) -> u64 {
        self.clock_ms.lock().unwrap().unwrap_or_else(|| {
            let since_epoch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            u64::try_from(since_epoch.as_millis()).unwrap()
        })
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
    }
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, HostError> {
    serde_json::from_value(value).map_err(|error| HostError::new("decode", error.to_string()))
}

fn call(host: &FakeHost, method: &str, input: Value) -> Result<Value, HostError> {
    let meta = api::CallMeta {
        service: SERVICE,
        method,
    };
    block_on(api::dispatch(host, &Gate::default(), meta, input))
}

fn turn_input(session_id: &str, base_url: Option<&str>) -> Value {
    let mut model = json!({ "provider": "openai", "model": "gpt-4o" });
    if let Some(url) = base_url {
        model["base_url"] = json!(url);
    }
    json!({
        "session_id": session_id,
        "prompt": "hello",
        "model_config": model
    })
}

fn ssh_host(host_id: &str, _target: &str) -> FakeHost {
    let host = FakeHost::default();
    *host.reserve_host_override.lock().unwrap() = Some(host_id.to_owned());
    host
}

#[test]
fn container_naming_is_deterministic_and_dns_safe() {
    let name = podman::container_name("My Session / 42!");
    assert!(name.starts_with("nacho-box-my-session-42-"));
    assert_eq!(name, podman::container_name("My Session / 42!"));
    assert_ne!(name, podman::container_name("My Session / 43!"));
}

#[test]
fn loopback_url_rewriting_handles_ipv4_and_localhost() {
    assert_eq!(
        tunnel::rewrite_loopback_url("http://127.0.0.1:7791/v1", 7791),
        Some("http://host.containers.internal:7791/v1".to_owned())
    );
    assert_eq!(
        tunnel::rewrite_loopback_url("http://localhost:7791/v1/chat", 42000),
        Some("http://host.containers.internal:42000/v1/chat".to_owned())
    );
    assert_eq!(
        tunnel::rewrite_loopback_url("https://api.openai.com/v1", 7791),
        None
    );
}

#[test]
fn configure_rejects_invalid_image() {
    let host = FakeHost::default();
    let dash = call(&host, "configure", json!({ "image": "--privileged" }))
        .expect_err("leading dash");
    assert_eq!(dash.code, "invalid_config");
    let space = call(&host, "configure", json!({ "image": "img evil" }))
        .expect_err("whitespace");
    assert_eq!(space.code, "invalid_config");
}

#[test]
fn run_turn_local_binds_workspace_rewrites_proxy_and_syncs_events() {
    let host = FakeHost::default();
    let res: TurnRes = decode(
        call(&host, "run_turn", turn_input("s1", Some("http://127.0.0.1:7791/v1")))
            .expect("run_turn"),
    )
    .expect("turn");
    assert_eq!(res.session_id, "s1");

    let streams = host.stream_calls.lock().unwrap();
    assert_eq!(streams.len(), 1);
    assert_eq!(streams[0].protocol, "nacho-turn");
    assert!(streams[0].url.contains("127.0.0.1:41234/sessions/s1/turn/stream"));
    assert!(
        streams[0]
            .body
            .as_deref()
            .unwrap_or_default()
            .contains("http://host.containers.internal:7791/v1")
    );

    let urls: Vec<String> = host.http_calls.lock().unwrap().iter().map(|r| r.url.clone()).collect();
    assert!(urls.iter().any(|u| u.ends_with("/status")));
    let mkdir = urls.iter().position(|u| u.ends_with("/service/service.shell_local/run"));
    let add = urls.iter().position(|u| u.ends_with("/service/service.projects/add"));
    assert!(mkdir.is_some() && mkdir < add);
    assert!(urls.iter().any(|u| u.ends_with("/service/service.projects/bind_session")));
    assert!(urls.iter().any(|u| u.ends_with("/events")));
}

#[test]
fn stuck_removing_exit_125_triggers_rm_and_retry() {
    let host = FakeHost::default();
    *host.fail_first_run_125.lock().unwrap() = true;
    let _: TurnRes = decode(
        call(&host, "run_turn", turn_input("s-recover", None)).expect("recovered"),
    )
    .expect("turn");
    let execs = host.exec_calls.lock().unwrap();
    assert!(execs.iter().any(|e| e.argv.get(1).map(String::as_str) == Some("rm")));
    assert_eq!(
        execs.iter().filter(|e| e.argv.first().map(String::as_str) == Some("sh")).count(),
        2
    );
}

#[test]
fn dead_container_is_force_removed_and_recreated() {
    let host = FakeHost::default();
    *host.inspect_override.lock().unwrap() = Some("dead".to_owned());
    let _: TurnRes = decode(
        call(&host, "run_turn", turn_input("s-dead", None)).expect("recreated"),
    )
    .expect("turn");
    let execs = host.exec_calls.lock().unwrap();
    assert!(execs.iter().any(|e| e.argv.get(1).map(String::as_str) == Some("rm")));
    assert!(execs.iter().any(|e| e.argv.first().map(String::as_str) == Some("sh")));
}

#[test]
fn remote_host_opens_forward_with_reverse_proxy_and_sleep_closes_and_releases() {
    let host = ssh_host("arch", "aria@arch");
    let _: TurnRes = decode(
        call(&host, "run_turn", turn_input("s-ssh", Some("http://127.0.0.1:7791/v1")))
            .expect("ssh run_turn"),
    )
    .expect("turn");
    let opens = host.forward_opens.lock().unwrap();
    assert_eq!(opens.len(), 1);
    assert_eq!(opens[0].host_id, "arch");
    match &opens[0].spec {
        dyna_compute_hosts_contracts::ForwardSpec::Tcp { reverse_tcp, .. } => {
            assert_eq!(reverse_tcp.get("__proxy__"), Some(&7791));
        }
        other => panic!("unexpected spec: {other:?}"),
    }
    drop(opens);

    let status: ComputeStatus =
        decode(call(&host, "compute_status", json!({ "session_id": "s-ssh" })).expect("status"))
            .expect("decode");
    assert_eq!(status.state, ComputeState::Awake);

    let slept: ComputeStatus =
        decode(call(&host, "sleep_compute", json!({ "session_id": "s-ssh" })).expect("sleep"))
            .expect("decode");
    assert_eq!(slept.state, ComputeState::Sleeping);
    assert!(host.released.lock().unwrap().contains(&"podman:s-ssh".to_owned()));
    assert!(!host.forward_closes.lock().unwrap().is_empty());
}

#[test]
fn token_generation_failure_errors_and_releases_reservation() {
    let host = FakeHost::default();
    *host.fail_token.lock().unwrap() = true;
    let err = call(&host, "run_turn", turn_input("s-tok", None)).expect_err("token fail");
    assert_eq!(err.code, "token_generation_failed");
    assert!(host.released.lock().unwrap().contains(&"podman:s-tok".to_owned()));
}

#[test]
fn readiness_wait_retries_until_http_200() {
    let host = FakeHost::default();
    *host.fail_status_count.lock().unwrap() = 2;
    let _: TurnRes =
        decode(call(&host, "run_turn", turn_input("s-ready", None)).expect("ready"))
            .expect("turn");
    let status_calls = host
        .http_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.url.ends_with("/status"))
        .count();
    assert_eq!(status_calls, 3);
}

#[test]
fn forward_open_failure_cleans_up_container_and_reservation() {
    let broken = ssh_host("arch", "aria@arch");
    *broken.fail_forward.lock().unwrap() = true;
    let err = call(&broken, "run_turn", turn_input("s-fail", None)).expect_err("forward fail");
    assert_eq!(err.code, "ssh_tunnel_failed");
    assert!(broken.released.lock().unwrap().contains(&"podman:s-fail".to_owned()));
    assert!(
        broken
            .exec_calls
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.argv.get(1).map(String::as_str) == Some("stop"))
    );
}

#[test]
fn compute_status_sets_can_pull_changes_only_when_awake() {
    let host = FakeHost::default();
    let none: ComputeStatus =
        decode(call(&host, "compute_status", json!({ "session_id": "s-cs" })).expect("none"))
            .expect("decode");
    assert_eq!(none.state, ComputeState::None);
    assert!(!none.can_pull_changes);

    let _: TurnRes =
        decode(call(&host, "run_turn", turn_input("s-cs", None)).expect("wake")).expect("turn");
    let awake: ComputeStatus =
        decode(call(&host, "compute_status", json!({ "session_id": "s-cs" })).expect("awake"))
            .expect("decode");
    assert_eq!(awake.state, ComputeState::Awake);
    assert!(awake.can_pull_changes);

    *host.inspect_override.lock().unwrap() = Some("exited".to_owned());
    let sleeping: ComputeStatus =
        decode(call(&host, "compute_status", json!({ "session_id": "s-cs" })).expect("sleep"))
            .expect("decode");
    assert_eq!(sleeping.state, ComputeState::Sleeping);
    assert!(!sleeping.can_pull_changes);
}

#[test]
fn remote_git_status_and_diff_proxy_to_box_git_local() {
    let host = FakeHost::default();
    let _: TurnRes =
        decode(call(&host, "run_turn", turn_input("s-git", None)).expect("wake")).expect("turn");
    *host.remote_git_status.lock().unwrap() = GitStatusRes {
        is_repo: true,
        branch: Some("main".to_owned()),
        files: vec![GitChangedFile {
            path: "src/lib.rs".to_owned(),
            status: "M".to_owned(),
            additions: 3,
            deletions: 1,
        }],
        total_additions: 3,
        total_deletions: 1,
    };
    *host.remote_git_diff.lock().unwrap() = GitDiffRes {
        path: "src/lib.rs".to_owned(),
        additions: 1,
        deletions: 0,
        lines: vec![DiffLine {
            kind: DiffLineKind::Add,
            line_no: Some(1),
            text: "pub fn hi() {}".to_owned(),
        }],
    };
    let status: GitStatusRes =
        decode(call(&host, "remote_git_status", json!({ "session_id": "s-git" })).expect("st"))
            .expect("decode");
    assert!(status.is_repo);
    assert_eq!(status.files.len(), 1);
    assert_eq!(status.files[0].path, "src/lib.rs");

    let diff: GitDiffRes = decode(
        call(
            &host,
            "remote_git_diff",
            json!({ "session_id": "s-git", "path": "src/lib.rs" }),
        )
        .expect("diff"),
    )
    .expect("decode");
    assert_eq!(diff.path, "src/lib.rs");
    assert_eq!(diff.lines.len(), 1);

    let urls: Vec<String> = host.http_calls.lock().unwrap().iter().map(|r| r.url.clone()).collect();
    assert!(urls.iter().any(|u| u.ends_with("/service/service.git_local/status")));
    assert!(urls.iter().any(|u| u.ends_with("/service/service.git_local/diff")));
}

fn bind_local_project(host: &FakeHost) {
    *host.session_project.lock().unwrap() = Some(ProjectInfo {
        id: "proj-local".to_owned(),
        name: "local".to_owned(),
        root_path: "/tmp/local-project".to_owned(),
        git_branch: Some("main".to_owned()),
        changed_count: 0,
    });
}

#[test]
fn pull_changes_git_repo_applies_modified_and_deletes_removed() {
    let host = FakeHost::default();
    bind_local_project(&host);
    let _: TurnRes =
        decode(call(&host, "run_turn", turn_input("s-pull-git", None)).expect("wake"))
            .expect("turn");
    *host.remote_git_status.lock().unwrap() = GitStatusRes {
        is_repo: true,
        branch: Some("main".to_owned()),
        files: vec![
            GitChangedFile {
                path: "hello.txt".to_owned(),
                status: "??".to_owned(),
                additions: 1,
                deletions: 0,
            },
            GitChangedFile {
                path: "obsolete.txt".to_owned(),
                status: "D".to_owned(),
                additions: 0,
                deletions: 1,
            },
        ],
        total_additions: 1,
        total_deletions: 1,
    };
    host.remote_files
        .lock()
        .unwrap()
        .insert("hello.txt".to_owned(), "from podman\n".to_owned());
    host.emitted_topics.lock().unwrap().clear();

    let res: PullChangesRes = decode(
        call(&host, "pull_changes", json!({ "session_id": "s-pull-git" })).expect("pull"),
    )
    .expect("decode");
    assert_eq!(res.applied_files, vec!["hello.txt".to_owned()]);
    assert_eq!(res.deleted_files, vec!["obsolete.txt".to_owned()]);
    assert_eq!(
        host.local_files.lock().unwrap().get("hello.txt").map(String::as_str),
        Some("from podman\n")
    );
    assert!(
        host.shell_calls
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.cwd == "/tmp/local-project" && c.command.contains("rm -f -- 'obsolete.txt'"))
    );
    assert!(host.emitted_topics.lock().unwrap().contains(&topics::UI_UPDATED.to_owned()));
}

#[test]
fn pull_changes_plain_directory_copies_syncable_files() {
    let host = FakeHost::default();
    bind_local_project(&host);
    let _: TurnRes =
        decode(call(&host, "run_turn", turn_input("s-pull-plain", None)).expect("wake"))
            .expect("turn");
    *host.remote_git_status.lock().unwrap() = GitStatusRes::default();
    {
        let mut remote = host.remote_files.lock().unwrap();
        remote.insert("notes.md".to_owned(), "created in box".to_owned());
        remote.insert("target/debug/bin".to_owned(), "ignored".to_owned());
        remote.insert("../escape.txt".to_owned(), "unsafe".to_owned());
    }
    host.emitted_topics.lock().unwrap().clear();

    let res: PullChangesRes = decode(
        call(&host, "pull_changes", json!({ "session_id": "s-pull-plain" })).expect("pull"),
    )
    .expect("decode");
    assert_eq!(res.applied_files, vec!["notes.md".to_owned()]);
    assert!(res.deleted_files.is_empty());
    let local = host.local_files.lock().unwrap();
    assert_eq!(local.get("notes.md").map(String::as_str), Some("created in box"));
    assert!(!local.contains_key("target/debug/bin"));
    assert!(!local.contains_key("../escape.txt"));
    assert!(host.emitted_topics.lock().unwrap().contains(&topics::UI_UPDATED.to_owned()));
}

#[test]
fn run_turn_pushes_local_project_files_to_box_workspace() {
    let host = FakeHost::default();
    bind_local_project(&host);
    host.local_files
        .lock()
        .unwrap()
        .insert("README.md".to_owned(), "# Nacho\n".to_owned());
    let _: TurnRes =
        decode(call(&host, "run_turn", turn_input("s-push", None)).expect("turn")).expect("turn");
    assert_eq!(
        host.remote_files.lock().unwrap().get("README.md").map(String::as_str),
        Some("# Nacho\n")
    );
}

#[test]
fn pull_changes_requires_awake_box_and_bound_project() {
    let host = FakeHost::default();
    let _: TurnRes =
        decode(call(&host, "run_turn", turn_input("s-err", None)).expect("wake")).expect("turn");
    let no_proj = call(&host, "pull_changes", json!({ "session_id": "s-err" }))
        .expect_err("no project");
    assert_eq!(no_proj.code, "no_project");

    bind_local_project(&host);
    *host.inspect_override.lock().unwrap() = Some("exited".to_owned());
    let sleeping = call(&host, "pull_changes", json!({ "session_id": "s-err" }))
        .expect_err("sleeping");
    assert_eq!(sleeping.code, "box_not_awake");
}

fn git_change(path: &str, status: &str) -> GitChangedFile {
    GitChangedFile {
        path: path.to_owned(),
        status: status.to_owned(),
        additions: 0,
        deletions: 0,
    }
}

#[test]
fn pull_changes_blocks_dot_git_and_handles_renames_and_staged_deletes() {
    let host = FakeHost::default();
    bind_local_project(&host);
    let _: TurnRes =
        decode(call(&host, "run_turn", turn_input("s-edge", None)).expect("wake")).expect("turn");
    *host.remote_git_status.lock().unwrap() = GitStatusRes {
        is_repo: true,
        branch: Some("main".to_owned()),
        files: vec![
            git_change(".git/HEAD", "D"),
            git_change(".git", "??"),
            git_change("old.txt -> new.txt", "R"),
            git_change("staged_del.txt", "MD"),
            git_change("added_del.txt", "AD"),
        ],
        total_additions: 0,
        total_deletions: 0,
    };
    {
        let mut remote = host.remote_files.lock().unwrap();
        remote.insert(".git".to_owned(), "evil".to_owned());
        remote.insert("new.txt".to_owned(), "renamed content".to_owned());
    }

    let res: PullChangesRes =
        decode(call(&host, "pull_changes", json!({ "session_id": "s-edge" })).expect("pull"))
            .expect("decode");
    assert_eq!(res.applied_files, vec!["new.txt".to_owned()]);
    assert_eq!(
        res.deleted_files,
        vec![
            "old.txt".to_owned(),
            "staged_del.txt".to_owned(),
            "added_del.txt".to_owned(),
        ]
    );
    let local = host.local_files.lock().unwrap();
    assert_eq!(local.get("new.txt").map(String::as_str), Some("renamed content"));
    assert!(!local.contains_key(".git"));
    let shells = host.shell_calls.lock().unwrap();
    assert!(!shells.iter().any(|c| c.command.contains(".git/HEAD")));
    assert!(shells.iter().any(|c| c.command.contains("rm -f -- 'old.txt'")));
    assert!(shells.iter().any(|c| c.command.contains("rm -f -- 'staged_del.txt'")));
    assert!(shells.iter().any(|c| c.command.contains("rm -f -- 'added_del.txt'")));
}

#[test]
fn run_turn_sets_reservation_ttl_and_renews_lease() {
    let host = FakeHost::default();
    let _: TurnRes =
        decode(call(&host, "run_turn", turn_input("s-lease", None)).expect("turn")).expect("turn");
    assert_eq!(*host.reserve_ttls.lock().unwrap(), vec![Some(300)]);
    let renewed = host.renewed.lock().unwrap();
    assert_eq!(renewed.len(), 2);
    assert!(renewed.iter().all(|id| id == "podman:s-lease"));
}

#[test]
fn native_manifest_matches_contract() {
    use nacho_kernel::PluginInstance;
    let plugin = RuntimePodmanNativePlugin::new();
    let manifest = plugin.describe();
    assert_eq!(manifest.id, ID);
    assert_eq!(manifest.provides, vec![SERVICE.to_owned()]);
    assert_eq!(
        manifest.requires,
        vec![
            services::STORAGE.to_owned(),
            services::RUNTIMES.to_owned(),
            services::HTTP.to_owned(),
            dyna_compute_hosts_contracts::COMPUTE_HOSTS.to_owned(),
            services::SHELL_LOCAL.to_owned(),
            services::FS_LOCAL.to_owned(),
            services::PROJECTS.to_owned(),
            services::SESSION.to_owned(),
            services::TIMER.to_owned(),
        ]
    );
}

#[test]
fn customizer_env_and_mount_validation_rejects_reserved_and_malformed_inputs() {
    let mut env = BTreeMap::new();
    env.insert("FOO".to_owned(), "bar".to_owned());
    let formatted = podman::format_env_file("secret-tok", &env).unwrap();
    assert_eq!(formatted, "NACHO_API_TOKEN=secret-tok\nFOO=bar\n");

    let mut reserved = BTreeMap::new();
    reserved.insert("NACHO_API_TOKEN".to_owned(), "hijack".to_owned());
    assert_eq!(
        podman::format_env_file("secret-tok", &reserved)
            .unwrap_err()
            .code,
        "invalid_customization"
    );

    for bad_val in ["line1\nline2", "line1\rline2"] {
        let mut bad = BTreeMap::new();
        bad.insert("FOO".to_owned(), bad_val.to_owned());
        assert_eq!(
            podman::format_env_file("secret-tok", &bad).unwrap_err().code,
            "invalid_customization"
        );
    }

    let ok_mount = [crate::customizer::BoxMountSpec {
        host_path: "/var/lib/shared".to_owned(),
        container_path: "/box/shared".to_owned(),
        read_only: true,
    }];
    assert!(podman::validate_extra_mounts(&ok_mount).is_ok());

    for (hp, cp) in [("/bad:host", "/box/shared"), ("/good", "/bad:container")] {
        let bad_mount = [crate::customizer::BoxMountSpec {
            host_path: hp.to_owned(),
            container_path: cp.to_owned(),
            read_only: false,
        }];
        assert_eq!(
            podman::validate_extra_mounts(&bad_mount).unwrap_err().code,
            "invalid_customization"
        );
    }
}

#[derive(Default)]
struct SweepHost {
    store: Mutex<BTreeMap<(String, String), Value>>,
    ps_stdout: Mutex<String>,
    exec_calls: Mutex<Vec<(String, Vec<String>)>>,
    timer_calls: Mutex<Vec<String>>,
    logs: Mutex<Vec<String>>,
    clock_ms: Mutex<u64>,
    records_after_ps: Mutex<Vec<(String, Value)>>,
}

impl SweepHost {
    fn ps_output(&self) -> String {
        let mut store = self.store.lock().unwrap();
        for (key, value) in self.records_after_ps.lock().unwrap().drain(..) {
            store.insert(("runtime_podman".to_owned(), key), value);
        }
        self.ps_stdout.lock().unwrap().clone()
    }
}

impl SweepHost {
    fn storage_call(&self, method: &str, input: &Value) -> Result<Value, HostError> {
        let ns = input["namespace"].as_str().unwrap_or_default().to_owned();
        let key = input["key"].as_str().unwrap_or_default().to_owned();
        match method {
            "kv_get" => {
                let value = self.store.lock().unwrap().get(&(ns, key)).cloned();
                Ok(json!({ "value": value }))
            }
            "kv_list" => {
                let prefix = input["prefix"].as_str().unwrap_or_default();
                let entries: Vec<Value> = self
                    .store
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((n, k), _)| *n == ns && k.starts_with(prefix))
                    .map(|((_, k), v)| json!({ "key": k, "value": v }))
                    .collect();
                Ok(json!({ "entries": entries }))
            }
            "kv_put" => {
                self.store
                    .lock()
                    .unwrap()
                    .insert((ns, key), input["value"].clone());
                Ok(Value::Null)
            }
            "kv_delete" => {
                self.store.lock().unwrap().remove(&(ns, key));
                Ok(Value::Null)
            }
            _ => Err(HostError::new("unknown", format!("storage.{method}"))),
        }
    }
}

impl Host for SweepHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let out = match (service, method) {
            (services::STORAGE, m) => self.storage_call(m, &input),
            (services::SHELL_LOCAL, "run") => Ok(json!({
                "stdout": "0123456789abcdef0123456789abcdef0123456789abcdef\n",
                "stderr": "",
                "exit_code": 0
            })),
            (dyna_compute_hosts_contracts::COMPUTE_HOSTS, "list") => Ok(json!({
                "hosts": [{
                    "id": "arch",
                    "label": "arch",
                    "cpu_milli_total": 8000,
                    "memory_mb_total": 16384,
                    "reachable": true
                }]
            })),
            (dyna_compute_hosts_contracts::COMPUTE_HOSTS, "renew" | "forward_renew") => {
                if method == "forward_renew"
                    && let Some(id) = input["forward_id"].as_str()
                {
                    self.logs.lock().unwrap().push(format!("forward_renew:{id}"));
                }
                Ok(Value::Null)
            }
            (dyna_compute_hosts_contracts::COMPUTE_HOSTS, "exec") => {
                let host_id = input["host_id"].as_str().unwrap_or_default().to_owned();
                let argv: Vec<String> = serde_json::from_value(input["argv"].clone()).unwrap();
                let is_ps = argv.get(1).map(String::as_str) == Some("ps");
                self.exec_calls.lock().unwrap().push((host_id, argv));
                let stdout = if is_ps {
                    self.ps_output()
                } else {
                    String::new()
                };
                Ok(json!({ "exit_code": 0, "stdout": stdout, "stderr": "" }))
            }
            (services::TIMER, m) => {
                self.timer_calls.lock().unwrap().push(m.to_owned());
                Ok(Value::Null)
            }
            (services::RUNTIMES, "register" | "unregister") => Ok(Value::Null),
            _ => Err(HostError::new("unknown", format!("{service}.{method}"))),
        };
        Box::pin(async move { out })
    }

    fn emit<'a>(&'a self, _topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }

    fn log(&self, level: &str, message: &str) {
        self.logs.lock().unwrap().push(format!("{level}:{message}"));
    }

    fn now_ms(&self) -> u64 {
        *self.clock_ms.lock().unwrap()
    }
}

#[test]
fn sweep_removes_unknown_labelled_boxes_keeps_known_and_logs() {
    let host = SweepHost::default();
    host.store.lock().unwrap().insert(
        ("runtime_podman".to_owned(), "instance_id".to_owned()),
        json!("inst-ours"),
    );
    host.store.lock().unwrap().insert(
        ("runtime_podman".to_owned(), "box:ses-known".to_owned()),
        json!({
            "session_id": "ses-known",
            "host_id": "arch",
            "container_name": "nacho-box-known",
            "volume_name": "nacho-box-known",
            "reservation_id": "res-1",
            "token": "tok",
            "remote_port": 7420,
            "local_port": 39000
        }),
    );
    *host.ps_stdout.lock().unwrap() = concat!(
        "nacho-box-known\tses-known\tinst-ours\n",
        "nacho-box-orphan\tses-orphan\tinst-ours\n",
        "nacho-box-other\tses-other\tinst-other\n",
        "nacho-box-legacy\tses-legacy\t\n",
    )
    .to_owned();

    block_on(api::mount(&host, &Gate::default())).unwrap();

    let calls = host.exec_calls.lock().unwrap();
    assert!(calls.iter().any(|(_, argv)| {
        argv.get(1).map(String::as_str) == Some("ps")
            && argv.iter().any(|arg| arg == "label=nacho.box.owner=inst-ours")
    }));
    let rm_targets: Vec<String> = calls
        .iter()
        .filter(|(_, argv)| argv.get(1).map(String::as_str) == Some("rm"))
        .filter_map(|(_, argv)| argv.last().cloned())
        .collect();
    assert_eq!(rm_targets, vec!["nacho-box-orphan".to_owned()]);
    assert!(
        host.logs
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("nacho-box-orphan") && line.contains("arch"))
    );
    assert!(
        host.logs
            .lock()
            .unwrap()
            .iter()
            .any(|line| line == "forward_renew:podman:nacho-box-known")
    );
    assert!(host.timer_calls.lock().unwrap().contains(&"schedule".to_owned()));
}

#[test]
fn sweep_aborts_when_stored_box_record_fails_to_decode() {
    let host = SweepHost::default();
    host.store.lock().unwrap().insert(
        ("runtime_podman".to_owned(), "instance_id".to_owned()),
        json!("inst-ours"),
    );
    host.store.lock().unwrap().insert(
        ("runtime_podman".to_owned(), "box:ses-corrupt".to_owned()),
        json!({ "not_a_box_record": true }),
    );
    *host.ps_stdout.lock().unwrap() = "nacho-box-orphan\tses-orphan\tinst-ours\n".to_owned();

    block_on(api::mount(&host, &Gate::default())).unwrap();

    let rm_count = host
        .exec_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, argv)| argv.get(1).map(String::as_str) == Some("rm"))
        .count();
    assert_eq!(rm_count, 0);
}

#[test]
fn mount_persists_instance_id_once() {
    let host = SweepHost::default();
    block_on(api::mount(&host, &Gate::default())).unwrap();
    let first = host
        .store
        .lock()
        .unwrap()
        .get(&("runtime_podman".to_owned(), "instance_id".to_owned()))
        .cloned();
    assert!(first.as_ref().and_then(Value::as_str).is_some_and(|s| s.starts_with("inst-")));
    block_on(api::mount(&host, &Gate::default())).unwrap();
    let second = host
        .store
        .lock()
        .unwrap()
        .get(&("runtime_podman".to_owned(), "instance_id".to_owned()))
        .cloned();
    assert_eq!(first, second);
}

#[test]
fn unmount_cancels_sweep_timer_and_leaves_boxes_running() {
    let host = SweepHost::default();
    block_on(api::unmount(&host)).unwrap();
    assert!(
        host.timer_calls
            .lock()
            .unwrap()
            .contains(&"cancel_owner".to_owned())
    );
    assert!(host.exec_calls.lock().unwrap().is_empty());
}
