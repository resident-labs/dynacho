use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use dyna_session_contracts::{
    DeliverRes, InterruptPendingRes, JobWait, JobWaitTransition, METHOD_DELIVER, METHOD_GET_NODE,
    METHOD_INTERRUPT_PENDING, SESSION_INBOX, SESSION_TREE, SessionTreeNode,
};
use nacho_contracts::runtime::{METHOD_SANDBOX_ENSURE, METHOD_SANDBOX_INVOKE_TOOL};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolRes;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::api;
use crate::host::{Gate, Host, HostError, HostFuture, encode};
use crate::manifest::SERVICE;
use crate::state::JobsState;

enum SandboxLaunchFault {
    Refused,
    LostReply,
    StartFails,
}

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
    interrupt_ms: Option<i64>,
    interrupt_after_launch: Option<String>,
    closed_sessions: BTreeSet<String>,
    job_holders: BTreeMap<String, String>,
    room_waits: bool,
    interrupt_calls: Vec<Value>,
    fail_exit_checks: bool,
    free_space_kib: Option<u64>,
    sandbox_workspace: String,
    space_probe_cwds: Vec<String>,
    next_pid: i64,
    finish_on_start: Option<(i32, String)>,
    sandbox_launch_stdout: Option<fn(String) -> String>,
    sandbox_launch_fault: Option<SandboxLaunchFault>,
    project: Option<String>,
    notices: Vec<Value>,
    fail_notices: usize,
    kv_put_error: Option<&'static str>,
    activity_calls: Vec<Value>,
    fail_activity: usize,
    tool_calls: Vec<(String, Value)>,
    timers: Vec<Value>,
    sandbox: Option<String>,
    unavailable_sandbox: Option<String>,
    sandbox_calls: Vec<(String, String)>,
    boxed_tools_digest: Option<String>,
    boxed_tool_exclusions: Vec<String>,
    boxed_tools_calls: Vec<(String, Value)>,
}

pub(crate) struct MockHost {
    state: Mutex<MockState>,
    gate: Gate,
    paused_command: Mutex<Option<(&'static str, Arc<Pause>)>>,
}

#[derive(Default)]
pub(crate) struct Pause {
    pub entered: Notify,
    pub resume: Notify,
    after_sandbox_dispatch: bool,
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
                interrupt_ms: None,
                interrupt_after_launch: None,
                closed_sessions: BTreeSet::new(),
                job_holders: BTreeMap::new(),
                room_waits: true,
                interrupt_calls: Vec::new(),
                fail_exit_checks: false,
                free_space_kib: None,
                sandbox_workspace: "/workspace".into(),
                space_probe_cwds: Vec::new(),
                next_pid: 4000,
                finish_on_start: None,
                sandbox_launch_stdout: None,
                sandbox_launch_fault: None,
                project: Some("/work".to_owned()),
                notices: Vec::new(),
                fail_notices: 0,
                kv_put_error: None,
                activity_calls: Vec::new(),
                fail_activity: 0,
                tool_calls: Vec::new(),
                timers: Vec::new(),
                sandbox: None,
                unavailable_sandbox: None,
                sandbox_calls: Vec::new(),
                boxed_tools_digest: None,
                boxed_tool_exclusions: Vec::new(),
                boxed_tools_calls: Vec::new(),
            }),
            gate: Gate::default(),
            paused_command: Mutex::new(None),
        })
    }

    pub(crate) fn set_sandbox(&self, id: &str) {
        self.state.lock().unwrap().sandbox = Some(id.to_owned());
    }

    pub(crate) fn set_boxed_tools_digest(&self, digest: &str) {
        self.state.lock().unwrap().boxed_tools_digest = Some(digest.to_owned());
    }

    pub(crate) fn set_boxed_tool_exclusions(&self, exclusions: &[&str]) {
        self.state.lock().unwrap().boxed_tool_exclusions =
            exclusions.iter().map(|name| (*name).to_owned()).collect();
    }

    pub(crate) fn boxed_tools_calls(&self) -> Vec<(String, Value)> {
        self.state.lock().unwrap().boxed_tools_calls.clone()
    }

    pub(crate) fn pause_next(&self, contains: &'static str) -> Arc<Pause> {
        self.pause_command(contains, false)
    }

    pub(crate) fn pause_inline_collect(&self) -> Arc<Pause> {
        self.pause_command("inline-tail.XXXXXX", true)
    }

    fn pause_command(&self, contains: &'static str, after_sandbox_dispatch: bool) -> Arc<Pause> {
        let pause = Arc::new(Pause {
            after_sandbox_dispatch,
            ..Pause::default()
        });
        *self.paused_command.lock().unwrap() = Some((contains, Arc::clone(&pause)));
        pause
    }

    pub(crate) fn stop_sandbox(&self, service: &str) {
        self.state.lock().unwrap().unavailable_sandbox = Some(service.to_owned());
    }

    pub(crate) fn restore_sandbox(&self) {
        self.state.lock().unwrap().unavailable_sandbox = None;
    }

    pub(crate) fn sandbox_calls(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().sandbox_calls.clone()
    }

    pub(crate) fn space_probe_cwds(&self) -> Vec<String> {
        self.state.lock().unwrap().space_probe_cwds.clone()
    }

    pub(crate) fn set_sandbox_workspace(&self, value: &str) {
        self.state.lock().unwrap().sandbox_workspace = value.to_owned();
    }

    pub(crate) fn set_free_space_kib(&self, value: Option<u64>) {
        self.state.lock().unwrap().free_space_kib = value;
    }

    pub(crate) fn set_project(&self, root: Option<&str>) {
        self.state.lock().unwrap().project = root.map(str::to_owned);
    }

    pub(crate) fn finish_on_start(&self, code: i32, out: &str) {
        self.state.lock().unwrap().finish_on_start = Some((code, out.to_owned()));
    }

    pub(crate) fn map_sandbox_launch_stdout(&self, transform: fn(String) -> String) {
        self.state.lock().unwrap().sandbox_launch_stdout = Some(transform);
    }

    pub(crate) fn lose_sandbox_launch_reply(&self) {
        self.state.lock().unwrap().sandbox_launch_fault = Some(SandboxLaunchFault::LostReply);
    }

    pub(crate) fn fail_sandbox_launch_start(&self) {
        self.state.lock().unwrap().sandbox_launch_fault = Some(SandboxLaunchFault::StartFails);
    }

    pub(crate) fn refuse_sandbox_launch(&self) {
        self.state.lock().unwrap().sandbox_launch_fault = Some(SandboxLaunchFault::Refused);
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

    pub(crate) fn mark_group_reused(&self, id: &str) {
        self.state
            .lock()
            .unwrap()
            .files
            .insert(format!("/tmp/dyna-jobs/{id}/pid"), "stale".to_owned());
    }

    pub(crate) fn write_exit_record(&self, id: &str, record: &str) {
        self.state
            .lock()
            .unwrap()
            .files
            .insert(format!("/tmp/dyna-jobs/{id}/exit"), record.to_owned());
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

    pub(crate) fn fail_kv_put(&self, error: Option<&'static str>) {
        self.state.lock().unwrap().kv_put_error = error;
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
        Self::post_message(&mut self.state.lock().unwrap(), reason);
    }

    pub(crate) fn interrupt_after_launch(&self, reason: &str) {
        self.state.lock().unwrap().interrupt_after_launch = Some(reason.to_owned());
    }

    pub(crate) fn mark_closed(&self, session: &str) {
        self.state
            .lock()
            .unwrap()
            .closed_sessions
            .insert(session.to_owned());
    }

    pub(crate) fn job_holder(&self, id: &str) -> Option<String> {
        self.state.lock().unwrap().job_holders.get(id).cloned()
    }

    pub(crate) fn without_room_waits(&self) {
        self.state.lock().unwrap().room_waits = false;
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

    pub(crate) fn activity_calls(&self) -> Vec<Value> {
        self.state.lock().unwrap().activity_calls.clone()
    }

    pub(crate) fn fail_activity(&self, count: usize) {
        self.state.lock().unwrap().fail_activity = count;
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

    fn pending(s: &mut MockState, input: Value) -> Value {
        s.interrupt_calls.push(input.clone());
        let reason = s.interrupt.clone().filter(|_| {
            s.interrupt_ms
                .zip(input["since_ms"].as_i64())
                .is_none_or(|(at, since)| at >= since)
        });
        serde_json::to_value(InterruptPendingRes {
            pending: reason.is_some(),
            reason,
        })
        .unwrap()
    }

    fn post_message(s: &mut MockState, reason: &str) {
        s.now_ms += 1;
        s.interrupt = Some(reason.to_owned());
        s.interrupt_ms = Some(s.now_ms);
    }

    fn start(s: &mut MockState, command: &str) -> (String, i32) {
        let dir = quoted(command);
        let id = dir.rsplit('/').next().unwrap().to_owned();
        let pgid = s.next_pid;
        s.next_pid += 1;
        s.alive.insert(pgid);
        s.pgids.insert(id.clone(), pgid);
        s.started.push(id.clone());
        if let Some(interrupt) = s.interrupt_after_launch.take() {
            Self::post_message(s, &interrupt);
        }
        s.files.insert(format!("{dir}/out"), String::new());
        let expiry_sec = number_after(command, "' sh ");
        let finish = if s.now_ms / 1000 >= expiry_sec {
            Some((125, String::new()))
        } else {
            s.finish_on_start.clone()
        };
        if let Some((code, out)) = finish {
            let ended = format!("{code}\n");
            s.files.insert(format!("{dir}/exit"), ended.clone());
            let path = format!("{dir}/out");
            s.files.insert(path.clone(), out);
            s.alive.remove(&pgid);
            if command.contains("@dyna-job-result:") {
                let marker = format!("@dyna-job-result:{id}@");
                let tail = Self::tail(s, &path, command);
                let frame = format!("{marker}{code} {} {tail}{marker}\n", s.now_ms / 1_000);
                let stdout = match s.sandbox_launch_stdout.take() {
                    Some(transform) => transform(frame),
                    None => frame,
                };
                return (stdout, 0);
            }
        }
        (String::new(), 0)
    }

    fn exec(s: &mut MockState, command: &str) -> (String, i32) {
        if command.starts_with("node -e ") && command.contains("server.listen(") {
            let digest = s.boxed_tools_digest.as_deref().unwrap_or_default();
            (format!("tools-aaaaaaaaaaaa.sock {digest}"), 0)
        } else if command.contains("setsid") {
            Self::start(s, command)
        } else if command.contains("tail -c +") {
            (Self::tail_from(s, command), 0)
        } else if command.starts_with("tail -c ") {
            (Self::tail(s, &quoted(command), command), 0)
        } else if command.starts_with("rm -rf ") {
            let dir = quoted(command);
            s.files.retain(|path, _| !path.starts_with(&dir));
            s.removed.push(dir);
            (String::new(), 0)
        } else if command.contains("kill -0") {
            Self::probe(s, command)
        } else {
            (String::new(), 127)
        }
    }

    fn probe(s: &mut MockState, command: &str) -> (String, i32) {
        let dir = quoted(command);
        let id = dir.rsplit('/').next().unwrap();
        let exit = s.files.get(&format!("{dir}/exit")).filter(|exit| {
            !command.contains("read -r code")
                || exit
                    .split_whitespace()
                    .next()
                    .is_some_and(|code| code.parse::<i32>().is_ok())
        });
        let status = if let Some(exit) = exit {
            format!("exit {exit}")
        } else if let Some(pgid) = s.pgids.get(id).copied() {
            if command.contains("echo unverified") && s.files.contains_key(&format!("{dir}/pid")) {
                return ("unverified".to_owned(), 0);
            }
            if s.alive.contains(&pgid) {
                if command.contains("kill -KILL") && !s.files.contains_key(&format!("{dir}/exit")) {
                    s.kills.push(pgid);
                    s.alive.remove(&pgid);
                }
                "alive".to_owned()
            } else {
                "gone".to_owned()
            }
        } else {
            "pending".to_owned()
        };
        (status, 0)
    }

    fn tail(s: &MockState, path: &str, command: &str) -> String {
        let keep = usize::try_from(number_after(command, "tail -c ")).unwrap_or(0);
        let bytes = s
            .files
            .get(path)
            .map_or(&[][..], |output| output.as_bytes());
        STANDARD.encode(&bytes[bytes.len().saturating_sub(keep)..])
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
        let path = command
            .split(" sh '")
            .nth(1)
            .unwrap()
            .split('\'')
            .next()
            .unwrap();
        let Some(exit) = s.files.get(path) else {
            s.now_ms += number_after(command, "timeout ") * 1000;
            return json!({ "stdout": "", "stderr": "", "exit_code": 124 });
        };
        let out_path = format!("{}/out", path.strip_suffix("/exit").unwrap());
        let tail = Self::tail(s, &out_path, command);
        json!({ "stdout": format!("{exit}{tail}"), "stderr": "", "exit_code": 0 })
    }

    fn shell(&self, input: &Value) -> Result<Value, HostError> {
        let command = input["command"].as_str().unwrap_or("").to_owned();
        let mut s = self.state.lock().unwrap();
        s.shells.push(command.clone());
        s.cwds.push(input["cwd"].as_str().unwrap_or("").to_owned());
        s.sessions
            .push(input["session_id"].as_str().map(str::to_owned));
        if s.fail_exit_checks && (command.contains("kill -0") || command.starts_with("timeout ")) {
            return Err(HostError::new("unavailable", "shell is down"));
        }
        if command.contains("df -k --output=avail --") {
            let path = quoted(command.rsplit_once("' sh ").unwrap().1);
            let cwd = s.files.get(&path).cloned().unwrap_or_default();
            s.space_probe_cwds.push(cwd.clone());
            return Ok(match s.free_space_kib.filter(|_| !cwd.is_empty()) {
                Some(kib) => json!({ "stdout": format!("Avail\n{kib}\n"), "exit_code": 0 }),
                None => json!({ "stdout": "", "exit_code": 1 }),
            });
        }
        if command.starts_with("timeout ") {
            return Ok(Self::slice(&mut s, &command));
        }
        if command.contains("pwd -P") && command.contains("setsid") {
            let cwd = input["cwd"]
                .as_str()
                .filter(|cwd| !cwd.is_empty())
                .unwrap_or(&s.sandbox_workspace)
                .to_owned();
            s.files.insert(format!("{}/cwd", quoted(&command)), cwd);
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

    fn append_activity(&self, input: Value) -> Result<Value, HostError> {
        let mut s = self.state.lock().unwrap();
        s.activity_calls.push(input);
        if s.fail_activity > 0 {
            s.fail_activity -= 1;
            return Err(HostError::new("unavailable", "session log is down"));
        }
        Ok(json!({}))
    }

    fn sandbox_exec(&self, service: &str, input: Value) -> Result<Value, HostError> {
        assert_eq!(input["tool_name"], "run_command");
        let session_id = input["session_id"].as_str().unwrap().to_owned();
        {
            let mut s = self.state.lock().unwrap();
            s.sandbox_calls.push((service.to_owned(), session_id));
            if s.unavailable_sandbox.as_deref() == Some(service) {
                return Err(HostError::new("unavailable", "sandbox is down"));
            }
        }
        let arguments = &input["arguments"];
        let launch = arguments["command"]
            .as_str()
            .is_some_and(|command| command.contains("setsid"));
        let fault = if launch {
            self.state.lock().unwrap().sandbox_launch_fault.take()
        } else {
            None
        };
        if matches!(fault, Some(SandboxLaunchFault::Refused)) {
            return Err(HostError::new(
                crate::shell::SANDBOX_EXEC_NOT_DISPATCHED,
                "sandbox refused the launch",
            ));
        }
        if matches!(fault, Some(SandboxLaunchFault::StartFails)) {
            return Ok(json!({
                "ok": false,
                "summary": "sandbox shell result",
                "output": "no setsid",
                "backend_used": "fake",
                "exit_code": 1,
            }));
        }
        let out = self.shell(arguments)?;
        if matches!(fault, Some(SandboxLaunchFault::LostReply)) {
            return Err(HostError::new("unavailable", "sandbox reply was lost"));
        }
        Ok(json!({
            "ok": out["exit_code"] == 0,
            "summary": "sandbox shell result",
            "output": out["stdout"],
            "backend_used": "fake",
            "exit_code": out["exit_code"],
        }))
    }

    fn boxed_tools(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let mut s = self.state.lock().unwrap();
        match method {
            "boxed_tools_available" => Ok(json!(s.boxed_tools_digest.is_some())),
            "boxed_tool_exclusions" => Ok(json!(s.boxed_tool_exclusions)),
            "issue_boxed_run" | "revoke_boxed_run" => {
                s.boxed_tools_calls.push((method.to_owned(), input));
                if method == "issue_boxed_run" {
                    Ok(json!({ "url": "http://box-fixture.invalid/mcp/boxed/s1/run1" }))
                } else {
                    Ok(Value::Null)
                }
            }
            _ => Err(HostError::new(
                "unknown_service",
                format!("service.dyna_acp_agent.{method}"),
            )),
        }
    }

    fn other(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        let mut s = self.state.lock().unwrap();
        match (service, method) {
            (services::RUNTIMES, "get_thread_sandbox") => Ok(json!({
                "session_id": input["session_id"], "runtime_id": s.sandbox
            })),
            (services::RUNTIMES, METHOD_SANDBOX_ENSURE) => Ok(json!({
                "session_id": input["session_id"],
                "runtime_id": if s.sandbox.as_deref() == Some("router") { "box-a" } else { s.sandbox.as_deref().unwrap() },
                "ready": true,
                "instance_id": (s.sandbox.as_deref() != Some("host")).then_some("fixture-box")
            })),
            (services::RUNTIMES, "list") => {
                let runtimes = ["box-a", "box-b"].map(|id| json!({
                    "id": id, "label": id, "service": format!("service.fake.{id}"), "plugin_id": id,
                    "icon": "", "description": ""
                }));
                Ok(json!({ "runtimes": runtimes, "default_runtime_id": "local" }))
            }
            (services::TIMER, _) => {
                s.timers.push(json!({ "method": method, "input": input }));
                Ok(json!({}))
            }
            (services::TOOLS, _) => {
                s.tool_calls.push((method.to_owned(), input));
                Ok(json!({}))
            }
            (services::CODEMODE, "run") => Ok(json!({
                "stdout": input["code"], "stderr": "", "exit_code": 0,
                "files_modified": [], "files_deleted": [], "backend_used": "bounded-test-interpreter"
            })),
            (services::PROJECTS, _) => {
                let project = s
                    .project
                    .as_ref()
                    .map(|root| json!({ "id": "p", "name": "p", "root_path": root }));
                Ok(json!({ "session_id": input["session_id"], "project": project }))
            }
            (SESSION_TREE, METHOD_GET_NODE) => {
                let session_id = input["session_id"].as_str().unwrap().to_owned();
                encode(&SessionTreeNode {
                    active: !s.closed_sessions.contains(&session_id),
                    session_id,
                    ..SessionTreeNode::default()
                })
            }
            (SESSION_INBOX, METHOD_INTERRUPT_PENDING) => Ok(Self::pending(&mut s, input)),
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

    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            let pause = {
                let mut paused = self.paused_command.lock().unwrap();
                let args = if method == METHOD_SANDBOX_INVOKE_TOOL {
                    &input["arguments"]
                } else {
                    &input
                };
                if paused.as_ref().is_some_and(|(pattern, _)| {
                    method == *pattern
                        || args["command"]
                            .as_str()
                            .is_some_and(|cmd| cmd.contains(*pattern))
                }) {
                    paused.take().map(|(_, pause)| pause)
                } else {
                    None
                }
            };
            if let Some(pause) = pause {
                if pause.after_sandbox_dispatch
                    || (service == "service.dyna_acp_agent" && method == "issue_boxed_run")
                {
                    let response = if pause.after_sandbox_dispatch {
                        assert_eq!(method, METHOD_SANDBOX_INVOKE_TOOL);
                        self.sandbox_exec(service, input)
                    } else {
                        self.boxed_tools(method, input)
                    };
                    pause.entered.notify_one();
                    pause.resume.notified().await;
                    return response;
                }
                pause.entered.notify_one();
                pause.resume.notified().await;
            }
            match (service, method) {
                (services::STORAGE, "kv_put")
                    if self.state.lock().unwrap().kv_put_error.is_some() =>
                {
                    let message = self.state.lock().unwrap().kv_put_error.unwrap_or_default();
                    Err(HostError::new("storage", message))
                }
                (services::STORAGE, _) => Ok(self.storage(method, &input)),
                (services::SHELL_LOCAL, _) => self.shell(&input),
                (SESSION_INBOX, METHOD_DELIVER) => self.notice(input),
                (services::SESSION, "append_event") => self.append_activity(input),
                (_, METHOD_SANDBOX_INVOKE_TOOL) => self.sandbox_exec(service, input),
                ("service.dyna_acp_agent", _) => self.boxed_tools(method, input),
                _ => self.other(service, method, input),
            }
        })
    }

    fn job_wait(&self, event: JobWait) -> HostFuture<'_, Result<bool, HostError>> {
        let mut s = self.state.lock().unwrap();
        let waiting = if !s.room_waits || s.closed_sessions.contains(&event.session_id) {
            false
        } else {
            match event.transition {
                JobWaitTransition::Background => {
                    s.job_holders.insert(event.id, event.session_id);
                    false
                }
                JobWaitTransition::Cancelled => {
                    s.job_holders.get(&event.id) == Some(&event.session_id)
                }
            }
        };
        Box::pin(async move { Ok(waiting) })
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
