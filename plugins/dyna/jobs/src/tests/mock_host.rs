use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use dyna_session_contracts::{
    DeliverRes, InterruptPendingRes, METHOD_DELIVER, METHOD_GET_NODE, METHOD_INTERRUPT_PENDING,
    SESSION_INBOX, SESSION_TREE, SessionTreeNode,
};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolRes;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Gate, Host, HostError, HostFuture};
use crate::manifest::{
    COMPUTE_HOSTS_SERVICE, LINK_CLIENT_SERVICE, LINK_SERVICE, OPS_SERVICE, SERVICE,
};
use crate::state::JobsState;

struct MockState {
    kv: BTreeMap<(String, String), Value>,
    now_ms: i64,
    files: BTreeMap<String, String>,
    shells: Vec<String>,
    cwds: Vec<String>,
    started: Vec<String>,
    pgids: BTreeMap<String, i64>,
    alive: BTreeSet<i64>,
    kills: Vec<i64>,
    removed: Vec<String>,
    sessions: Vec<Option<String>>,
    cancel_slices: usize,
    interrupt: Option<String>,
    interrupt_calls: Vec<Value>,
    fail_exit_checks: bool,
    next_pid: i64,
    finish_on_start: Option<(i32, String)>,
    project: Option<String>,
    notices: Vec<Value>,
    fail_notices: usize,
    tool_calls: Vec<(String, Value)>,
    timers: Vec<Value>,
    hosts: Vec<String>,
    systemd_exit: i32,
    remote_execs: Vec<(String, String)>,
    op_submits: Vec<Value>,
    approve_state: Option<Arc<JobsState>>,
    is_guest: bool,
    link_calls: Vec<Value>,
    link_reply: Value,
    link_allows: Vec<Value>,
}

pub(crate) struct MockHost {
    state: Mutex<MockState>,
    gate: Gate,
}

fn quoted(command: &str) -> String {
    let start = command.find('\'').map_or(0, |at| at + 1);
    let rest = &command[start..];
    rest[..rest.find('\'').unwrap_or(rest.len())].to_owned()
}

fn number_after(command: &str, marker: &str) -> i64 {
    let rest = command.split(marker).nth(1).unwrap_or("");
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().unwrap_or(0)
}

impl MockHost {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(MockState {
                kv: BTreeMap::new(),
                now_ms: 1_000_000,
                files: BTreeMap::new(),
                shells: Vec::new(),
                cwds: Vec::new(),
                started: Vec::new(),
                pgids: BTreeMap::new(),
                alive: BTreeSet::new(),
                kills: Vec::new(),
                removed: Vec::new(),
                sessions: Vec::new(),
                cancel_slices: 0,
                interrupt: None,
                interrupt_calls: Vec::new(),
                fail_exit_checks: false,
                next_pid: 4000,
                finish_on_start: None,
                project: Some("/work".to_owned()),
                notices: Vec::new(),
                fail_notices: 0,
                tool_calls: Vec::new(),
                timers: Vec::new(),
                hosts: Vec::new(),
                systemd_exit: 0,
                remote_execs: Vec::new(),
                op_submits: Vec::new(),
                approve_state: None,
                is_guest: false,
                link_calls: Vec::new(),
                link_reply: json!({
                    "ok": true,
                    "summary": "forwarded",
                    "output": "forwarded output",
                    "additions": 0,
                    "deletions": 0
                }),
                link_allows: Vec::new(),
            }),
            gate: Gate::default(),
        })
    }

    pub(crate) fn set_project(&self, root: Option<&str>) {
        self.state.lock().unwrap().project = root.map(str::to_owned);
    }

    pub(crate) fn finish_on_start(&self, code: i32, out: &str) {
        self.state.lock().unwrap().finish_on_start = Some((code, out.to_owned()));
    }

    pub(crate) fn finish_job(&self, id: &str, code: i32, out: &str) {
        let mut s = self.state.lock().unwrap();
        let dir = format!("/tmp/dyna-jobs/{id}");
        let secs = s.now_ms / 1000;
        s.files
            .insert(format!("{dir}/exit"), format!("{code} {secs}\n"));
        s.files.insert(format!("{dir}/out"), out.to_owned());
        if let Some(pgid) = s.pgids.get(id).copied() {
            s.alive.remove(&pgid);
        }
    }

    pub(crate) fn write_out(&self, id: &str, out: &str) {
        let path = format!("/tmp/dyna-jobs/{id}/out");
        self.state
            .lock()
            .unwrap()
            .files
            .insert(path, out.to_owned());
    }

    pub(crate) fn lose(&self, id: &str) {
        let mut s = self.state.lock().unwrap();
        if let Some(pgid) = s.pgids.get(id).copied() {
            s.alive.remove(&pgid);
        }
    }

    pub(crate) fn advance(&self, ms: i64) {
        self.state.lock().unwrap().now_ms += ms;
    }

    pub(crate) fn fail_notices(&self, count: usize) {
        self.state.lock().unwrap().fail_notices = count;
    }

    pub(crate) fn started(&self) -> Vec<String> {
        self.state.lock().unwrap().started.clone()
    }

    pub(crate) fn pgid(&self, id: &str) -> i64 {
        self.state.lock().unwrap().pgids[id]
    }

    pub(crate) fn shells(&self) -> Vec<String> {
        self.state.lock().unwrap().shells.clone()
    }

    pub(crate) fn cwds(&self) -> Vec<String> {
        self.state.lock().unwrap().cwds.clone()
    }

    pub(crate) fn row_count(&self) -> usize {
        let s = self.state.lock().unwrap();
        s.kv.keys()
            .filter(|(_, key)| key.starts_with("job:"))
            .count()
    }

    pub(crate) fn removed(&self) -> Vec<String> {
        self.state.lock().unwrap().removed.clone()
    }

    pub(crate) fn fail_exit_checks(&self) {
        self.state.lock().unwrap().fail_exit_checks = true;
    }

    pub(crate) fn cancel_slices(&self, count: usize) {
        self.state.lock().unwrap().cancel_slices = count;
    }

    pub(crate) fn set_interrupt(&self, reason: &str) {
        self.state.lock().unwrap().interrupt = Some(reason.to_owned());
    }

    pub(crate) fn interrupt_calls(&self) -> Vec<Value> {
        self.state.lock().unwrap().interrupt_calls.clone()
    }

    pub(crate) fn sessions(&self) -> Vec<Option<String>> {
        self.state.lock().unwrap().sessions.clone()
    }

    pub(crate) fn kills(&self) -> Vec<i64> {
        self.state.lock().unwrap().kills.clone()
    }

    pub(crate) fn notices(&self) -> Vec<Value> {
        self.state.lock().unwrap().notices.clone()
    }

    pub(crate) fn tool_calls(&self) -> Vec<(String, Value)> {
        self.state.lock().unwrap().tool_calls.clone()
    }

    pub(crate) fn timers(&self) -> Vec<Value> {
        self.state.lock().unwrap().timers.clone()
    }

    pub(crate) fn row(&self, id: &str) -> Value {
        let key = ("dyna.jobs".to_owned(), format!("job:{id}"));
        self.state.lock().unwrap().kv[&key].clone()
    }

    pub(crate) fn put_row(&self, id: &str, row: Value) {
        let key = ("dyna.jobs".to_owned(), format!("job:{id}"));
        self.state.lock().unwrap().kv.insert(key, row);
    }

    pub(crate) fn set_hosts(&self, hosts: &[&str]) {
        self.state.lock().unwrap().hosts = hosts.iter().map(|s| (*s).to_owned()).collect();
    }

    pub(crate) fn set_systemd_ok(&self, ok: bool) {
        self.state.lock().unwrap().systemd_exit = i32::from(!ok);
    }

    pub(crate) fn approve_with(&self, state: Arc<JobsState>) {
        self.state.lock().unwrap().approve_state = Some(state);
    }

    pub(crate) fn set_guest(&self, guest: bool) {
        self.state.lock().unwrap().is_guest = guest;
    }

    pub(crate) fn set_link_reply(&self, reply: Value) {
        self.state.lock().unwrap().link_reply = reply;
    }

    pub(crate) fn remote_execs(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().remote_execs.clone()
    }

    pub(crate) fn op_submits(&self) -> Vec<Value> {
        self.state.lock().unwrap().op_submits.clone()
    }

    pub(crate) fn link_calls(&self) -> Vec<Value> {
        self.state.lock().unwrap().link_calls.clone()
    }

    pub(crate) fn link_allows(&self) -> Vec<Value> {
        self.state.lock().unwrap().link_allows.clone()
    }

    fn storage(&self, method: &str, input: &Value) -> Value {
        let mut s = self.state.lock().unwrap();
        let ns = input["namespace"].as_str().unwrap_or("").to_owned();
        let key = input["key"].as_str().unwrap_or("").to_owned();
        match method {
            "kv_get" => json!({ "value": s.kv.get(&(ns, key)).cloned() }),
            "kv_put" => {
                s.kv.insert((ns, key), input["value"].clone());
                json!({})
            }
            "kv_delete" => {
                s.kv.remove(&(ns, key));
                json!({})
            }
            _ => {
                let prefix = input["prefix"].as_str().unwrap_or("");
                let entries: Vec<Value> =
                    s.kv.iter()
                        .filter(|((n, k), _)| *n == ns && k.starts_with(prefix))
                        .map(|((_, k), v)| json!({ "key": k, "value": v }))
                        .collect();
                json!({ "entries": entries })
            }
        }
    }

    fn start(s: &mut MockState, command: &str) -> (String, i32) {
        let after = command.split("dyna-jobs/").nth(1).unwrap_or("");
        let id = after.split('"').next().unwrap_or("").to_owned();
        let dir = format!("/tmp/dyna-jobs/{id}");
        let pgid = s.next_pid;
        s.next_pid += 1;
        s.alive.insert(pgid);
        s.pgids.insert(id.clone(), pgid);
        s.started.push(id.clone());
        s.files.insert(format!("{dir}/out"), String::new());
        if let Some((code, out)) = s.finish_on_start.clone() {
            s.files.insert(format!("{dir}/exit"), format!("{code}\n"));
            s.files.insert(format!("{dir}/out"), out);
            s.alive.remove(&pgid);
        }
        (format!("{dir}\n{pgid}\n"), 0)
    }

    fn exec(s: &mut MockState, command: &str) -> (String, i32) {
        if command.contains("setsid") {
            Self::start(s, command)
        } else if command.starts_with("test -f ") {
            match s.files.get(&quoted(command)) {
                Some(content) => (content.clone(), 0),
                None => (String::new(), 1),
            }
        } else if command.starts_with("tail -c +") {
            (Self::tail_from(s, command), 0)
        } else if command.starts_with("tail -c ") {
            let keep = usize::try_from(number_after(command, "tail -c ")).unwrap_or(0);
            let content = s.files.get(&quoted(command)).cloned().unwrap_or_default();
            let bytes = content.as_bytes();
            (
                STANDARD.encode(&bytes[bytes.len().saturating_sub(keep)..]),
                0,
            )
        } else if command.starts_with("rm -rf ") {
            let dir = quoted(command);
            s.files.retain(|path, _| !path.starts_with(&dir));
            s.removed.push(dir);
            (String::new(), 0)
        } else if command.starts_with("( kill -TERM") {
            let pgid = number_after(command, "-TERM -- -");
            s.kills.push(pgid);
            s.alive.remove(&pgid);
            (String::new(), 0)
        } else if command.starts_with("kill -0") {
            let pgid = number_after(command, "-- -");
            (String::new(), i32::from(!s.alive.contains(&pgid)))
        } else {
            (String::new(), 127)
        }
    }

    fn tail_from(s: &MockState, command: &str) -> String {
        let from = usize::try_from(number_after(command, "tail -c +")).unwrap_or(1);
        let cap = usize::try_from(number_after(command, "head -c ")).unwrap_or(0);
        let content = s.files.get(&quoted(command)).cloned().unwrap_or_default();
        let bytes = content.as_bytes();
        let rest = bytes.get(from.max(1) - 1..).unwrap_or(&[]);
        STANDARD.encode(&rest[..rest.len().min(cap)])
    }

    fn slice(s: &mut MockState, command: &str) -> Value {
        if s.cancel_slices > 0 {
            s.cancel_slices -= 1;
            return json!({ "stdout": "", "stderr": "Command cancelled.", "exit_code": 130 });
        }
        let path = command.rsplit('\'').nth(1).unwrap_or("").to_owned();
        if !s.files.contains_key(&path) {
            s.now_ms += number_after(command, "timeout ") * 1000;
            return json!({ "stdout": "", "stderr": "", "exit_code": 124 });
        }
        json!({ "stdout": "", "stderr": "", "exit_code": 0 })
    }

    fn shell(&self, input: &Value) -> Result<Value, HostError> {
        let command = input["command"].as_str().unwrap_or("").to_owned();
        let mut s = self.state.lock().unwrap();
        s.shells.push(command.clone());
        s.cwds.push(input["cwd"].as_str().unwrap_or("").to_owned());
        s.sessions
            .push(input["session_id"].as_str().map(str::to_owned));
        if command.starts_with("timeout ") {
            return Ok(Self::slice(&mut s, &command));
        }
        if s.fail_exit_checks && command.starts_with("test -f ") {
            return Err(HostError::new("unavailable", "shell is down"));
        }
        let (mut stdout, code) = Self::exec(&mut s, &command);
        if stdout.len() > 65_536 {
            stdout.truncate(65_536);
            stdout.push_str("\n... (truncated)");
        }
        Ok(json!({ "stdout": stdout, "stderr": "", "exit_code": code }))
    }

    fn notice(&self, input: Value) -> Result<Value, HostError> {
        let mut s = self.state.lock().unwrap();
        if s.fail_notices > 0 {
            s.fail_notices -= 1;
            return Err(HostError::new("unavailable", "rooms is down"));
        }
        let text = input["text"].as_str().unwrap_or("").to_owned();
        let woken_at_post = s
            .kv
            .iter()
            .filter(|((_, k), _)| k.starts_with("job:"))
            .find(|(_, row)| text.contains(&format!("job {} ", row["id"].as_str().unwrap_or("?"))))
            .map(|(_, row)| row["woken"].clone());
        let mut recorded = input;
        recorded["woken_at_post"] = json!(woken_at_post);
        s.notices.push(recorded);
        Ok(serde_json::to_value(DeliverRes {
            delivered: true,
            woke: true,
        })
        .unwrap())
    }

    fn compute_exec(&self, input: &Value) -> Result<Value, HostError> {
        let host_id = input["host_id"].as_str().unwrap_or("").to_owned();
        let command = input["argv"][2].as_str().unwrap_or("").to_owned();
        let mut s = self.state.lock().unwrap();
        s.remote_execs.push((host_id, command.clone()));
        if command == "systemd-run --user --scope true" {
            let code = s.systemd_exit;
            return Ok(json!({ "stdout": "", "stderr": "", "exit_code": code }));
        }
        if command.starts_with("timeout ") {
            return Ok(Self::slice(&mut s, &command));
        }
        let (stdout, code) = Self::exec(&mut s, &command);
        Ok(json!({ "stdout": stdout, "stderr": "", "exit_code": code }))
    }

    fn other(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        let mut s = self.state.lock().unwrap();
        match (service, method) {
            (services::TIMER, _) => {
                s.timers.push(json!({ "method": method, "input": input }));
                Ok(json!({}))
            }
            (services::TOOLS, _) => {
                s.tool_calls.push((method.to_owned(), input));
                Ok(json!({}))
            }
            (services::PROJECTS, _) => {
                let project = s
                    .project
                    .as_ref()
                    .map(|root| json!({ "id": "p", "name": "p", "root_path": root }));
                Ok(json!({ "session_id": input["session_id"], "project": project }))
            }
            (SESSION_INBOX, METHOD_INTERRUPT_PENDING) => {
                s.interrupt_calls.push(input);
                let reason = s.interrupt.clone();
                Ok(serde_json::to_value(InterruptPendingRes {
                    pending: reason.is_some(),
                    reason,
                })
                .unwrap())
            }
            (SESSION_TREE, METHOD_GET_NODE) => {
                let session_id = input["session_id"].as_str().unwrap_or("").to_owned();
                if session_id == "ghost" {
                    return Err(HostError::new("session_not_found", "session not found"));
                }
                Ok(serde_json::to_value(SessionTreeNode {
                    session_id,
                    scope_id: "room1".to_owned(),
                    parent_id: None,
                    ancestors: Vec::new(),
                    children: Vec::new(),
                    ..SessionTreeNode::default()
                })
                .unwrap())
            }
            (COMPUTE_HOSTS_SERVICE, "list") => {
                let hosts: Vec<Value> = s.hosts.iter().map(|id| json!({ "id": id })).collect();
                Ok(json!({ "hosts": hosts }))
            }
            (LINK_CLIENT_SERVICE, "call") => {
                s.link_calls.push(input);
                Ok(s.link_reply.clone())
            }
            (LINK_SERVICE, "allow") => {
                s.link_allows.push(input);
                Ok(json!({}))
            }
            _ => Err(HostError::new(
                "unknown_service",
                format!("{service}.{method}"),
            )),
        }
    }
}

impl Host for MockHost {
    fn gate(&self) -> &Gate {
        &self.gate
    }

    fn is_guest(&self) -> bool {
        self.state.lock().unwrap().is_guest
    }

    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        if service == OPS_SERVICE && method == "op_submit" {
            let approve_state = {
                let mut s = self.state.lock().unwrap();
                s.op_submits.push(input.clone());
                s.approve_state.clone()
            };
            return Box::pin(async move {
                let Some(jobs_state) = approve_state else {
                    return Ok(json!({ "operation": { "id": "op_1", "state": "pending" } }));
                };
                let exec_input = json!({ "args": input["args"] });
                let output =
                    api::dispatch(&jobs_state, self, (SERVICE, "execute_approved"), exec_input)
                        .await?;
                Ok(json!({
                    "operation": {
                        "id": "op_1",
                        "state": "done",
                        "result": { "ok": true, "summary": "ok", "output": output }
                    }
                }))
            });
        }
        let res = match (service, method) {
            (services::STORAGE, _) => Ok(self.storage(method, &input)),
            (services::SHELL_LOCAL, _) => self.shell(&input),
            (COMPUTE_HOSTS_SERVICE, "exec") => self.compute_exec(&input),
            (SESSION_INBOX, METHOD_DELIVER) => self.notice(input),
            _ => self.other(service, method, input),
        };
        Box::pin(async move { res })
    }

    fn sleep(&self, ms: u64) -> HostFuture<'_, ()> {
        self.state.lock().unwrap().now_ms += i64::try_from(ms).unwrap_or(0);
        Box::pin(async {})
    }

    fn now_ms(&self) -> i64 {
        self.state.lock().unwrap().now_ms
    }
}

pub(crate) fn rig() -> (JobsState, Arc<MockHost>) {
    (JobsState::new(), MockHost::new())
}

pub(crate) async fn tool(
    (state, host): (&JobsState, &Arc<MockHost>),
    session: &str,
    name: &str,
    arguments: Value,
) -> InvokeToolRes {
    let input = json!({ "session_id": session, "tool_name": name, "arguments": arguments });
    let out = api::dispatch(state, host.as_ref(), (SERVICE, "invoke_tool"), input)
        .await
        .unwrap();
    serde_json::from_value(out).unwrap()
}
