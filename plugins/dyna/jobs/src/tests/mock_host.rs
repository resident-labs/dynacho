use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use dyna_session_contracts::{
    BoxedToolExclusions, BoxedToolExclusionsStatus, DeliverRes, InterruptPendingRes, JobWait,
    JobWaitTransition, METHOD_DELIVER, METHOD_GET_NODE, METHOD_INTERRUPT_PENDING,
    METHOD_SESSION_RUNTIME_KIND, SESSION_INBOX, SESSION_TREE, SessionRuntimeKind,
    SessionRuntimeKindRes, SessionTreeNode,
};
use nacho_contracts::compute::{
    ComputeCapability, ComputeEnsureRes, ComputeTier, SessionCapabilitiesRes,
};
use nacho_contracts::services;
use nacho_contracts::tools::InvokeToolRes;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::api;
use crate::boxed_tools::{
    BoxedRuns, BoxedStream, BoxedStreamOpen, BoxedStreamTransport, HostFrame, SandboxFrame,
    SubcallSink,
};
use crate::host::{Gate, Host, HostError, HostFuture, encode};
use crate::manifest::{SERVICE, TOPIC_BOXED_TOOL_EXCLUSIONS};
use crate::sandbox::PendingEnsures;
use crate::state::JobsState;

enum SandboxLaunchFault {
    Refused,
    LostReply,
    StartFails,
}

#[derive(Default)]
pub(crate) struct LegacySpy {
    pub(crate) shell_local: usize,
    pub(crate) codemode: usize,
    pub(crate) projects: usize,
}

pub(crate) struct MockStreamTransport {
    frames: Mutex<VecDeque<Result<Option<SandboxFrame>, HostError>>>,
    opened: Mutex<Vec<BoxedStreamOpen>>,
    sent: Mutex<Vec<HostFrame>>,
    closed: Mutex<usize>,
    hold_after_frames: bool,
}

impl MockStreamTransport {
    pub(crate) fn with_frames(frames: Vec<SandboxFrame>) -> Arc<Self> {
        Arc::new(Self {
            frames: Mutex::new(frames.into_iter().map(|f| Ok(Some(f))).collect()),
            opened: Mutex::new(Vec::new()),
            sent: Mutex::new(Vec::new()),
            closed: Mutex::new(0),
            hold_after_frames: false,
        })
    }

    pub(crate) fn opened(&self) -> Vec<(String, String, String)> {
        self.opened
            .lock()
            .unwrap()
            .iter()
            .map(|o| (o.session_id.clone(), o.run_id.clone(), o.script.clone()))
            .collect()
    }

    pub(crate) fn sent(&self) -> Vec<HostFrame> {
        self.sent.lock().unwrap().clone()
    }
}

struct MockBoxedStream {
    transport: Arc<MockStreamTransport>,
    hold: Arc<Notify>,
}

impl BoxedStream for MockBoxedStream {
    fn next_frame(&mut self) -> HostFuture<'_, Result<Option<SandboxFrame>, HostError>> {
        let next = self.transport.frames.lock().unwrap().pop_front();
        let hold = self.transport.hold_after_frames;
        let notify = Arc::clone(&self.hold);
        Box::pin(async move {
            match next {
                Some(frame) => frame,
                None if hold => {
                    notify.notified().await;
                    Ok(None)
                }
                None => Ok(None),
            }
        })
    }

    fn send_frame(&mut self, frame: HostFrame) -> HostFuture<'_, Result<(), HostError>> {
        let is_cancel = matches!(frame, HostFrame::Cancel);
        self.transport.sent.lock().unwrap().push(frame);
        if is_cancel {
            self.hold.notify_waiters();
        }
        Box::pin(async { Ok(()) })
    }

    fn close(&mut self) -> HostFuture<'_, ()> {
        *self.transport.closed.lock().unwrap() += 1;
        self.hold.notify_waiters();
        Box::pin(async {})
    }
}

impl BoxedStreamTransport for MockStreamTransport {
    fn open_stream<'a>(
        &'a self,
        req: BoxedStreamOpen,
    ) -> HostFuture<'a, Result<Box<dyn BoxedStream>, HostError>> {
        self.opened.lock().unwrap().push(req);
        let stream: Box<dyn BoxedStream> = Box::new(MockBoxedStream {
            transport: Arc::new(Self {
                frames: Mutex::new(std::mem::take(&mut *self.frames.lock().unwrap())),
                opened: Mutex::new(Vec::new()),
                sent: Mutex::new(Vec::new()),
                closed: Mutex::new(0),
                hold_after_frames: self.hold_after_frames,
            }),
            hold: Arc::new(Notify::new()),
        });
        Box::pin(async move { Ok(stream) })
    }
}

pub(crate) struct SharedMockTransport {
    inner: Arc<MockStreamTransport>,
}

impl SharedMockTransport {
    pub(crate) fn new(inner: Arc<MockStreamTransport>) -> Arc<Self> {
        Arc::new(Self { inner })
    }
}

impl BoxedStreamTransport for SharedMockTransport {
    fn open_stream<'a>(
        &'a self,
        req: BoxedStreamOpen,
    ) -> HostFuture<'a, Result<Box<dyn BoxedStream>, HostError>> {
        self.inner.opened.lock().unwrap().push(req);
        let stream: Box<dyn BoxedStream> = Box::new(MockBoxedStream {
            transport: Arc::clone(&self.inner),
            hold: Arc::new(Notify::new()),
        });
        Box::pin(async move { Ok(stream) })
    }
}

#[derive(Default)]
struct ComputeSpy {
    ready_events: Vec<Value>,
    ready_error: Option<HostError>,
    ensure_errors: VecDeque<Option<HostError>>,
    ensure_calls: usize,
    clear_calls: usize,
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
    notices: Vec<Value>,
    feed_notices: Vec<Value>,
    fail_notices: usize,
    fail_feed: usize,
    kv_put_error: Option<&'static str>,
    kv_delete_error: Option<&'static str>,
    activity_calls: Vec<Value>,
    fail_activity: usize,
    tool_calls: Vec<(String, Value)>,
    tool_invoke_replies: VecDeque<(i64, Result<Value, HostError>)>,
    boxed_call_denial: Option<String>,
    boxed_call_hook_error: Option<HostError>,
    timers: Vec<Value>,
    sandbox: Option<String>,
    sandbox_tier: ComputeTier,
    sandbox_workspace_id: Option<String>,
    compute: ComputeSpy,
    unavailable_sandbox: Option<String>,
    sandbox_calls: Vec<(String, String)>,
    sandbox_exec_args: Vec<Value>,
    boxed_tool_exclusions: Vec<String>,
    boxed_transport: Option<Arc<dyn BoxedStreamTransport>>,
    spy: LegacySpy,
}

pub(crate) struct MockHost {
    inner: Arc<MockHostInner>,
}

pub(crate) struct MockHostInner {
    state: Mutex<MockState>,
    gate: Gate,
    boxed_runs: BoxedRuns,
    pending_ensures: PendingEnsures,
    subcall_sink: SubcallSink,
    paused_command: Mutex<Option<(&'static str, Arc<Pause>)>>,
}

impl std::ops::Deref for MockHost {
    type Target = MockHostInner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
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
            inner: Arc::new(MockHostInner {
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
                notices: Vec::new(),
                feed_notices: Vec::new(),
                fail_notices: 0,
                fail_feed: 0,
                kv_put_error: None,
                kv_delete_error: None,
                activity_calls: Vec::new(),
                fail_activity: 0,
                tool_calls: Vec::new(),
                tool_invoke_replies: VecDeque::new(),
                boxed_call_denial: None,
                boxed_call_hook_error: None,
                timers: Vec::new(),
                sandbox: Some("box-a".to_owned()),
                sandbox_tier: ComputeTier::Container,
                sandbox_workspace_id: Some("ws-1".to_owned()),
                compute: ComputeSpy::default(),
                unavailable_sandbox: None,
                sandbox_calls: Vec::new(),
                sandbox_exec_args: Vec::new(),
                boxed_tool_exclusions: Vec::new(),
                boxed_transport: None,
                spy: LegacySpy::default(),
            }),
            gate: Gate::default(),
            boxed_runs: BoxedRuns::default(),
            pending_ensures: PendingEnsures::default(),
            subcall_sink: SubcallSink::default(),
            paused_command: Mutex::new(None),
        }),
        })
    }

    pub(crate) fn set_sandbox(&self, id: &str) {
        let mut s = self.state.lock().unwrap();
        s.sandbox = Some(id.to_owned());
        s.sandbox_tier = ComputeTier::Container;
    }

    pub(crate) fn set_sandbox_workspace_id(&self, workspace_id: Option<&str>) {
        self.state.lock().unwrap().sandbox_workspace_id = workspace_id.map(str::to_owned);
    }

    pub(crate) fn fail_compute_ready(&self, code: &str, message: &str) {
        self.state.lock().unwrap().compute.ready_error = Some(HostError::new(code, message));
    }

    pub(crate) fn compute_ready_events(&self) -> Vec<Value> {
        self.state.lock().unwrap().compute.ready_events.clone()
    }

    pub(crate) fn queue_compute_ensure_error(&self, err: Option<HostError>) {
        self.state.lock().unwrap().compute.ensure_errors.push_back(err);
    }

    pub(crate) fn compute_ensure_calls(&self) -> usize {
        self.state.lock().unwrap().compute.ensure_calls
    }

    pub(crate) fn compute_clear_calls(&self) -> usize {
        self.state.lock().unwrap().compute.clear_calls
    }

    pub(crate) fn set_isolate_only(&self, id: &str) {
        let mut s = self.state.lock().unwrap();
        s.sandbox = Some(id.to_owned());
        s.sandbox_tier = ComputeTier::Isolate;
    }

    pub(crate) fn clear_sandbox(&self) {
        self.state.lock().unwrap().sandbox = None;
    }

    pub(crate) fn set_boxed_transport(&self, transport: Arc<dyn BoxedStreamTransport>) {
        self.state.lock().unwrap().boxed_transport = Some(transport);
    }

    pub(crate) fn set_boxed_tool_exclusions(&self, exclusions: &[&str]) {
        self.state.lock().unwrap().boxed_tool_exclusions =
            exclusions.iter().map(|name| (*name).to_owned()).collect();
    }

    pub(crate) fn push_tool_invoke_reply(&self, advance_ms: i64, reply: Result<Value, HostError>) {
        self.state
            .lock()
            .unwrap()
            .tool_invoke_replies
            .push_back((advance_ms, reply));
    }

    pub(crate) fn set_boxed_call_denial(&self, denial: Option<&str>) {
        self.state.lock().unwrap().boxed_call_denial = denial.map(str::to_owned);
    }

    pub(crate) fn set_boxed_call_hook_error(&self, error: Option<HostError>) {
        self.state.lock().unwrap().boxed_call_hook_error = error;
    }

    pub(crate) fn legacy_spy(&self) -> (usize, usize, usize) {
        let s = self.state.lock().unwrap();
        (s.spy.shell_local, s.spy.codemode, s.spy.projects)
    }

    pub(crate) fn assert_zero_legacy_calls(&self) {
        let (shell_local, codemode, projects) = self.legacy_spy();
        assert_eq!(
            (shell_local, codemode, projects),
            (0, 0, 0),
            "expected zero legacy calls (shell_local, codemode, projects)"
        );
    }

    pub(crate) fn pause_next(&self, contains: &'static str) -> Arc<Pause> {
        self.pause_command(contains, false)
    }

    pub(crate) fn pause_inline_collect(&self) -> Arc<Pause> {
        self.pause_command("inline-tail.XXXXXX", true)
    }

    pub(crate) fn pause_ensure_response(&self) -> Arc<Pause> {
        self.pause_command("ensure", true)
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

    pub(crate) fn fail_kv_delete(&self, error: Option<&'static str>) {
        self.state.lock().unwrap().kv_delete_error = error;
    }

    pub(crate) fn fail_feed(&self, count: usize) {
        self.state.lock().unwrap().fail_feed = count;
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

    pub(crate) fn sandbox_exec_args(&self) -> Vec<Value> {
        self.state.lock().unwrap().sandbox_exec_args.clone()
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

    pub(crate) fn kills(&self) -> Vec<i64> {
        self.state.lock().unwrap().kills.clone()
    }

    pub(crate) fn notices(&self) -> Vec<Value> {
        self.state.lock().unwrap().notices.clone()
    }

    pub(crate) fn feed_notices(&self) -> Vec<Value> {
        self.state.lock().unwrap().feed_notices.clone()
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
        if command.contains("setsid") {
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
        if input["session_id"].as_str().unwrap_or("").is_empty() {
            if s.fail_feed > 0 {
                s.fail_feed -= 1;
                return Err(HostError::new("unavailable", "rooms is down"));
            }
            s.feed_notices.push(input);
            return Ok(serde_json::to_value(DeliverRes {
                delivered: true,
                woke: false,
            })
            .unwrap());
        }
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
        assert_eq!(input["arguments"]["backend"], "container");
        let session_id = input["session_id"].as_str().unwrap().to_owned();
        {
            let mut s = self.state.lock().unwrap();
            s.sandbox_calls.push((service.to_owned(), session_id));
            s.sandbox_exec_args.push(input["arguments"].clone());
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

    fn compute(&self, method: &str, input: Value) -> Result<Value, HostError> {
        let mut s = self.state.lock().unwrap();
        let session_id = input["session_id"].as_str().unwrap_or("").to_owned();
        match method {
            "capabilities" => {
                let capabilities = match s.sandbox.as_deref() {
                    Some(id) if !id.is_empty() && id != "local" => vec![
                        ComputeCapability::WorkspaceFiles,
                        ComputeCapability::Shell,
                        ComputeCapability::CodeExec,
                        ComputeCapability::ExecStream,
                    ],
                    _ => Vec::new(),
                };
                encode(&SessionCapabilitiesRes {
                    session_id,
                    capabilities,
                })
            }
            "ensure" => {
                s.compute.ensure_calls += 1;
                if let Some(Some(err)) = s.compute.ensure_errors.pop_front() {
                    return Err(err);
                }
                let Some(id) = s
                    .sandbox
                    .as_deref()
                    .filter(|id| !id.is_empty() && *id != "local")
                else {
                    return Err(HostError::new(
                        "compute_unavailable",
                        "no compute provider is available for this session",
                    ));
                };
                let provider_id = if id == "router" { "box-a" } else { id };
                let service = format!("service.fake.{provider_id}");
                encode(&ComputeEnsureRes {
                    session_id,
                    provider_id: provider_id.to_owned(),
                    service,
                    tier: s.sandbox_tier,
                    generation: Some("gen-1".to_owned()),
                    workspace_id: s.sandbox_workspace_id.clone(),
                    capabilities: vec![
                        ComputeCapability::WorkspaceFiles,
                        ComputeCapability::Shell,
                        ComputeCapability::CodeExec,
                        ComputeCapability::ExecStream,
                    ],
                    detail: None,
                })
            }
            "clear" => {
                s.compute.clear_calls += 1;
                Ok(Value::Null)
            }
            _ => Err(HostError::new(
                "unknown_method",
                format!("service.compute.{method}"),
            )),
        }
    }

    fn other(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        let mut s = self.state.lock().unwrap();
        match (service, method) {
            (services::SHELL_LOCAL, _) => {
                s.spy.shell_local += 1;
                Err(HostError::new(
                    "forbidden_legacy_service",
                    "service.shell_local must never be called",
                ))
            }
            (services::CODEMODE, _) => {
                s.spy.codemode += 1;
                Err(HostError::new(
                    "forbidden_legacy_service",
                    "service.codemode must never be called",
                ))
            }
            (services::PROJECTS, _) => {
                s.spy.projects += 1;
                Err(HostError::new(
                    "forbidden_legacy_service",
                    "service.projects must never be called",
                ))
            }
            (services::TIMER, _) => {
                s.timers.push(json!({ "method": method, "input": input }));
                Ok(json!({}))
            }
            (services::TOOLS, "list_defs") => {
                s.tool_calls.push((method.to_owned(), input));
                Ok(json!({ "tools": [] }))
            }
            (services::TOOLS, "invoke") => {
                s.tool_calls.push((method.to_owned(), input));
                if let Some((advance_ms, reply)) = s.tool_invoke_replies.pop_front() {
                    s.now_ms += advance_ms;
                    reply
                } else {
                    Ok(json!({
                        "ok": true,
                        "summary": "mock tool ok",
                        "output": "mock-tool-output"
                    }))
                }
            }
            (services::TOOLS, _) => {
                s.tool_calls.push((method.to_owned(), input));
                Ok(json!({}))
            }
            (SESSION_TREE, method) => Self::session_tree(&s, method, input),
            (SESSION_INBOX, METHOD_INTERRUPT_PENDING) => Ok(Self::pending(&mut s, input)),
            _ => Err(HostError::new(
                "unknown_service",
                format!("{service}.{method}"),
            )),
        }
    }

    fn session_tree(s: &MockState, method: &str, input: Value) -> Result<Value, HostError> {
        match method {
            METHOD_GET_NODE => {
                let session_id = input["session_id"].as_str().unwrap().to_owned();
                encode(&SessionTreeNode {
                    active: !s.closed_sessions.contains(&session_id),
                    scope_id: format!("room-of-{session_id}"),
                    session_id,
                    ..SessionTreeNode::default()
                })
            }
            METHOD_SESSION_RUNTIME_KIND => {
                let kind = if s.boxed_tool_exclusions.is_empty() {
                    SessionRuntimeKind::Native
                } else {
                    SessionRuntimeKind::Acp
                };
                encode(&SessionRuntimeKindRes { kind })
            }
            _ => Err(HostError::new(
                "unknown_service",
                format!("{SESSION_TREE}.{method}"),
            )),
        }
    }
}

impl Host for MockHost {
    fn clone_host(&self) -> Arc<dyn Host> {
        Arc::new(Self {
            inner: Arc::clone(&self.inner),
        })
    }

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
                let args = if method == "invoke_tool" {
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
                if pause.after_sandbox_dispatch {
                    let response = match (service, method) {
                        (services::COMPUTE, "ensure") => self.compute(method, input),
                        (_, "invoke_tool") => self.sandbox_exec(service, input),
                        _ => panic!("unexpected after_sandbox_dispatch on {service}.{method}"),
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
                (services::STORAGE, "kv_delete")
                    if self.state.lock().unwrap().kv_delete_error.is_some() =>
                {
                    let message = self
                        .state
                        .lock()
                        .unwrap()
                        .kv_delete_error
                        .unwrap_or_default();
                    Err(HostError::new("storage", message))
                }
                (services::STORAGE, _) => Ok(self.storage(method, &input)),
                (SESSION_INBOX, METHOD_DELIVER) => self.notice(input),
                (services::SESSION, "append_event") => self.append_activity(input),
                (services::COMPUTE, _) => self.compute(method, input),
                (_, "invoke_tool") => self.sandbox_exec(service, input),
                _ => self.other(service, method, input),
            }
        })
    }

    fn emit<'a>(&'a self, topic: &'a str, payload: Value) -> HostFuture<'a, Result<Value, HostError>> {
        let reply = if topic == TOPIC_BOXED_TOOL_EXCLUSIONS {
            let exclusions = self.state.lock().unwrap().boxed_tool_exclusions.clone();
            let session_id = payload["session_id"].as_str().unwrap_or("").to_owned();
            encode(&BoxedToolExclusions {
                session_id,
                status: BoxedToolExclusionsStatus::Bound {
                    policy_exclusions: exclusions,
                },
            })
        } else if topic == dyna_session_contracts::TOPIC_COMPUTE_READY {
            let mut s = self.state.lock().unwrap();
            s.compute.ready_events.push(payload.clone());
            if let Some(err) = s.compute.ready_error.clone() {
                Err(err)
            } else {
                Ok(payload)
            }
        } else if topic == dyna_session_contracts::TOPIC_BOXED_TOOL_CALL {
            let (hook_error, denial) = {
                let s = self.state.lock().unwrap();
                (s.boxed_call_hook_error.clone(), s.boxed_call_denial.clone())
            };
            if let Some(err) = hook_error {
                Err(err)
            } else if let Some(reason) = denial {
                let mut reply = payload;
                if let Some(obj) = reply.as_object_mut() {
                    obj.insert("denial".to_owned(), json!(reason));
                }
                Ok(reply)
            } else {
                Ok(payload)
            }
        } else {
            Ok(payload)
        };
        Box::pin(async move { reply })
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

    fn boxed_transport(&self) -> Option<Arc<dyn BoxedStreamTransport>> {
        self.state.lock().unwrap().boxed_transport.clone()
    }

    fn boxed_runs(&self) -> &BoxedRuns {
        &self.boxed_runs
    }

    fn pending_ensures(&self) -> &PendingEnsures {
        &self.pending_ensures
    }

    fn subcall_sink(&self) -> &SubcallSink {
        &self.subcall_sink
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
