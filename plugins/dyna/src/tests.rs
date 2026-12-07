use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use dyna_room::types::{BoxState, DeliveryState, Principal, SessionState, Surface};
use dyna_session_contracts::{
    ApiProfileBinding, METHOD_STAGE_API_TURN, PROFILES_SERVICE, StageApiTurnReq,
};
use nacho_contracts::agent::{
    LoopCheckpoint,
    LoopPhase, PreModelMessage, PreModelPayload, ResumeReq, RunTurnReq, TurnRes,
};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq, LogAppendReq, LogAppendRes,
    LogEntry, LogReadReq, LogReadRes,
};
use nacho_contracts::timer::{CancelTimerReq, ScheduleTimerReq};
use nacho_contracts::tools::InvokeToolRes;
use serde_json::{Value, json};

use crate::api::{self, CallMeta, RoomsState};
use crate::fold::load_session;
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::{
    SERVICE, TOPIC_APPROVAL_CHECK, TOPIC_SESSION_STEP, TOPIC_SESSION_TURN_SETTLED,
};
use crate::models::{ActiveTurn, FeedEntry, RoomsConfig, SteerSessionRes};
use crate::ops::{
    self, CreateRoomRes, ListSessionsRes, MoveSessionRes, PostInput, PostReq, PostRes,
    SetSessionPausedRes, StartSessionRes,
};
use crate::pre_model;
use crate::store;
use crate::wake;

mod acp_admission;
mod activity;
mod attachments;
mod handoff_boundary;
mod handoff_log;
mod hydrate;
mod input_provenance;
mod job_replies;
mod pre_model_tests;
mod profiles;
mod push;
mod push_lifecycle;
mod push_recovery;
mod runtime_route;
mod seams;
mod quota_deferral;
mod terminal_recovery;

const AVAILABILITY_TOPIC: &str = "dyna.rooms.availability";

type OpsSubmitFn = Box<dyn Fn(Value) -> Result<Value, HostError> + Send + Sync>;
type DeliverPostHook = Box<dyn Fn(&Value) -> Result<Value, HostError> + Send + Sync>;

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    fail_put: Mutex<Option<String>>,
    fail_delete_key: Mutex<Option<String>>,
    logs: Mutex<BTreeMap<String, Vec<LogEntry>>>,
    fail_next_log_append: Mutex<bool>,
    log_read_calls: Mutex<usize>,
    resp_holds: Mutex<BTreeMap<String, Vec<Value>>>,
    pending_background_jobs: Mutex<BTreeMap<String, Value>>,
    pending_background_calls: Mutex<Vec<String>>,
    turn_results: Mutex<VecDeque<Result<TurnRes, HostError>>>,
    turn_reqs: Mutex<Vec<RunTurnReq>>,
    resume_reqs: Mutex<Vec<ResumeReq>>,
    loop_steers: Mutex<Vec<Value>>,
    wakes: Mutex<Vec<(String, String)>>,
    events: Mutex<Vec<(String, Value)>>,
    handler_calls: Mutex<Vec<(String, Value)>>,
    handler_results: Mutex<VecDeque<Result<Value, HostError>>>,
    ops_submit: Option<OpsSubmitFn>,
    shell_calls: Mutex<Vec<(String, Value)>>,
    session_events: Mutex<Vec<Value>>,
    fail_activity: bool,
    loop_running: Mutex<bool>,
    runtimes_cancel: Mutex<bool>,
    cancels: Mutex<Vec<(String, Value)>>,
    get_events_fails: Mutex<bool>,
    get_events_page_limit: Option<usize>,
    project_lookup_fails: Mutex<bool>,
    profiles_calls: Mutex<Vec<(String, Value)>>,
    profile_runtimes: Mutex<BTreeMap<String, String>>,
    profile_providers: Mutex<BTreeMap<String, String>>,
    profile_api_bindings: Mutex<BTreeMap<String, ApiProfileBinding>>,
    profile_accounts: Mutex<BTreeMap<String, String>>,
    thread_runtimes: Mutex<Vec<(String, String)>>,
    default_runtime_id: Mutex<Option<String>>,
    session_computes: Mutex<Vec<(String, Option<String>)>>,
    native_compute_pins: Mutex<BTreeMap<String, String>>,
    compute_clears: Mutex<Vec<String>>,
    cf_compute_clears: Mutex<Vec<String>>,
    unpin_compute_calls: Mutex<Vec<String>>,
    unpin_compute_error: Mutex<Option<String>>,
    turn_expected_runtimes: Mutex<Vec<Option<String>>>,
    runtime_steers: Mutex<Vec<Value>>,
    runtime_steer_reply: Mutex<Option<Result<Value, HostError>>>,
    commands_calls: Mutex<Vec<(String, Value)>>,
    local_writes: Mutex<Vec<Value>>,
    handoff_checkpoint: Mutex<Option<LoopCheckpoint>>,
    selected_account: Mutex<Option<String>>,
    acquire_switch_from: Mutex<Option<String>>,
    acquire_requests: Mutex<Vec<Value>>,
    native_binding: Mutex<Option<Value>>,
    clears: Mutex<Vec<(String, Value)>>,
    account_providers: Mutex<Vec<dyna_accounts_contracts::AccountProvider>>,
    fail_provider_list: Mutex<bool>,
    clear_failure: Mutex<Option<String>>,
    clear_busy: Mutex<Option<String>>,
    now_ms: Mutex<Option<i64>>,
    timers: Mutex<Vec<ScheduleTimerReq>>,
    timer_cancels: Mutex<Vec<String>>,
    availability_replies: Mutex<VecDeque<Result<Value, HostError>>>,
    availability_by_provider: Mutex<BTreeMap<String, Value>>,
    availability_default: Mutex<Option<Value>>,
    availability_requests: Mutex<Vec<Value>>,
    sessions: Mutex<BTreeMap<String, nacho_contracts::session::SessionMeta>>,
    sandbox_ensures: Mutex<Vec<(String, String)>>,
    sandbox_not_ready: Mutex<bool>,
    sandbox_instance_id: Mutex<Option<String>>,
    workspace_prepares: Mutex<Vec<Value>>,
    workspace_prepare_error: Mutex<Option<String>>,
    fail_release: Mutex<Option<String>>,
    release_passthrough: std::sync::atomic::AtomicBool,
    barriers: Mutex<BTreeMap<String, (usize, Arc<Barrier>)>>,
    barrier_hits: Mutex<BTreeMap<String, usize>>,
    fail_next_session_list: Mutex<bool>,
    list_session_calls: Mutex<usize>,
    timeline: Mutex<Vec<String>>,
    deliver_post_hook: Mutex<Option<DeliverPostHook>>,
    codemode_admission_tool: Mutex<Option<String>>,
    codemode_admission_calls: Mutex<Vec<Value>>,
}

#[derive(Default)]
struct Barrier {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl FakeHost {
    fn set_now_ms(&self, ms: i64) {
        *self.now_ms.lock().unwrap_or_else(|e| e.into_inner()) = Some(ms);
    }

    fn push_availability(&self, reply: Value) {
        self.availability_replies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(Ok(reply));
    }

    fn fail_availability(&self, message: &str) {
        self.availability_replies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(Err(HostError::new("unavailable", message)));
    }

    fn set_availability(&self, provider_id: &str, reply: Value) {
        self.availability_by_provider
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(provider_id.to_owned(), reply);
    }

    fn set_availability_default(&self, reply: Value) {
        *self
            .availability_default
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(reply);
    }

    fn start_availability(&self, input: Value) -> Result<Value, HostError> {
        self.availability_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(input.clone());
        if let Some(reply) = self
            .availability_replies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
        {
            return reply;
        }
        let provider = input["provider_id"].as_str().unwrap_or_default().to_owned();
        if let Some(reply) = self
            .availability_by_provider
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&provider)
            .cloned()
        {
            return Ok(reply);
        }
        if let Some(reply) = self
            .availability_default
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Ok(reply);
        }
        Ok(json!({ "kind": "not_deferred" }))
    }

    fn availability_asks(&self) -> Vec<Value> {
        self.availability_requests
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn availability_timers(&self) -> Vec<ScheduleTimerReq> {
        self.timers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|timer| timer.topic == AVAILABILITY_TOPIC)
            .cloned()
            .collect()
    }

    fn cancel_timer(&self, input: Value) -> Result<Value, HostError> {
        let req: CancelTimerReq = decode(input)?;
        self.timer_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(req.timer_id);
        Ok(json!({ "cancelled": true }))
    }

    fn barrier(&self, key: &str) -> Arc<Barrier> {
        self.barrier_after(key, 1)
    }

    fn barrier_after(&self, key: &str, nth: usize) -> Arc<Barrier> {
        let barrier = Arc::new(Barrier::default());
        self.barriers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_owned(), (nth, Arc::clone(&barrier)));
        self.barrier_hits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.to_owned(), 0);
        barrier
    }

    async fn wait_at_barrier(&self, key: &str) {
        let hit = {
            let mut hits = self.barrier_hits.lock().unwrap_or_else(|e| e.into_inner());
            let hit = hits.entry(key.to_owned()).or_insert(0);
            *hit += 1;
            *hit
        };
        let barrier = {
            let mut barriers = self.barriers.lock().unwrap_or_else(|e| e.into_inner());
            match barriers.get(key) {
                Some((nth, _)) if *nth == hit => barriers.remove(key).map(|(_, barrier)| barrier),
                _ => None,
            }
        };
        let Some(barrier) = barrier else {
            return;
        };
        let released = barrier.release.notified();
        barrier.entered.notify_one();
        released.await;
    }

    fn mark(&self, event: String) {
        self.timeline
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event);
    }

    fn has_marked(&self, event: &str) -> bool {
        self.timeline
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|e| e == event)
    }

    fn marks(&self) -> Vec<String> {
        self.timeline
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn add_resp_hold(&self, session_id: &str, kind: &str, id: &str, label: &str) {
        self.resp_holds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.to_owned())
            .or_default()
            .push(json!({"id": id, "kind": kind, "label": label, "session_id": session_id}));
    }

    fn clear_resp_hold(&self, session_id: &str, kind: &str, id: &str) {
        if let Some(list) = self
            .resp_holds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(session_id)
        {
            list.retain(|h| !(h["kind"] == kind && h["id"] == id));
        }
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            ("service.ui.shell" | services::UI, _) => self.shell_call(method, input),
            (services::COMMANDS, _) => Ok(self.commands_call(method, input)),
            (services::TIMER, "schedule") => self.schedule_timer(input),
            (services::TIMER, "cancel") => self.cancel_timer(input),
            (services::TIMER, "cancel_owner") => Ok(json!({ "cancelled": 0 })),
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (services::STORAGE, "kv_delete") => self.kv_delete(input),
            (services::STORAGE, "log_append") => self.log_append(input),
            (services::STORAGE, "log_read") => self.log_read(input),
            (services::RUNTIMES, "run_turn") | (services::LOOP, "run_turn") => self.run_turn(input),
            (services::RUNTIMES, "resume") | (services::LOOP, "resume") => self.resume_turn(input),
            (services::SESSION, "get_events") => self.get_events(&input),
            (services::PROJECTS, "get_session_project") => {
                if *self.project_lookup_fails.lock().unwrap() {
                    Err(HostError::new("unavailable", "project lookup failed"))
                } else {
                    Ok(json!({"session_id": input["session_id"], "project": null}))
                }
            }
            (services::SESSION, "create_session") => self.create_session(input),
            (services::SESSION, "create_child_session") => self.create_child_session(input),
            (services::SESSION, "get_session") => self.get_session_meta(input),
            (services::SESSION, "list_sessions") => self.list_sessions(),
            (services::LOOP, "turn_status") => Ok(self.loop_turn_status(&input)),
            (svc @ (services::RUNTIMES | services::LOOP), "cancel_turn")
                if svc == services::LOOP
                    || *self.runtimes_cancel.lock().unwrap_or_else(|e| e.into_inner()) =>
            {
                self.record_cancel(svc, input)
            }
            (services::RUNTIMES, "set_thread_runtime") => Ok(self.record_thread_runtime(&input)),
            (services::RUNTIMES, "get_thread_runtime") => Ok(self.get_thread_runtime(&input)),
            (services::RUNTIMES, "list") => Ok(self.list_test_runtimes()),
            (services::COMPUTE, "set_session_compute") => Ok(self.record_session_compute(&input)),
            (services::COMPUTE, "ensure") => self.record_compute_ensure(&input),
            (services::RUNTIMES, "unpin_compute") => self.record_unpin_compute(&input),
            ("service.compute.cloudflare", "clear") => self.record_cf_compute_clear(&input),
            (services::COMPUTE, "clear") => {
                if let Some(sid) = input["session_id"].as_str() {
                    self.compute_clears
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(sid.to_owned());
                    self.native_compute_pins
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(sid);
                }
                Ok(Value::Null)
            }
            (services::RUNTIMES | "service.mock.cli", "steer") => self.record_runtime_steer(input),
            (services::LOOP, "steer") => self.record_steer(input),
            (services::FS_LOCAL, "write") => self.record_local_write(input),
            (svc, "deliver_post") => self.deliver_post(svc, input),
            _ => self.handle_handoff(service, method, input),
        }
    }

    fn handle_handoff(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::SESSION, "get_checkpoint") => {
                Ok(json!({"checkpoint": *self.handoff_checkpoint.lock().unwrap()}))
            }
            (
                dyna_accounts_contracts::ACCOUNTS_SERVICE,
                dyna_accounts_contracts::ACQUIRE_ACCOUNT,
            ) => {
                let continuing = input["continuing"] == true;
                self.acquire_requests.lock().unwrap().push(input);
                if let Some(from) = self.acquire_switch_from.lock().unwrap().take() {
                    assert!(continuing);
                    return Ok(json!({"kind":"switch", "from_account_id":from}));
                }
                let account = self.selected_account.lock().unwrap();
                Ok(json!({"kind":"use", "account_id":account.as_deref().unwrap_or("mock-account")}))
            }
            (_, dyna_accounts_contracts::SESSION_BINDING) => Ok(self
                .native_binding
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| json!({"unusable":false,"in_flight":false}))),
            (PROFILES_SERVICE, METHOD_STAGE_API_TURN) => self.profiles_call(method, input),
            (services::SESSION, "append_event") => {
                if self.fail_activity && input["kind"] == "activity" {
                    return Err(HostError::new("unavailable", "activity append failed"));
                }
                self.session_events.lock().unwrap().push(input);
                Ok(Value::Null)
            }
            (
                dyna_accounts_contracts::ACCOUNTS_SERVICE,
                dyna_accounts_contracts::LIST_ACCOUNT_PROVIDERS,
            ) => {
                if *self.fail_provider_list.lock().unwrap() {
                    return Err(HostError::new("unavailable", "provider list failed"));
                }
                Ok(json!({"providers": *self.account_providers.lock().unwrap()}))
            }
            (dyna_accounts_contracts::ACCOUNTS_SERVICE, "start_availability") => {
                self.start_availability(input)
            }
            (services::LOOP, "clear")
            | (_, dyna_accounts_contracts::RESET_ACCOUNT_CONVERSATION) => {
                self.record_clear(service, input)
            }
            (_, dyna_accounts_contracts::CHECK_NARROW_READY) => Ok(Value::Null),
            _ => Err(HostError::new("service_not_found", format!("{service}.{method}"))),
        }
    }

    fn create_session(&self, input: Value) -> Result<Value, HostError> {
        let req: nacho_contracts::session::CreateSessionReq = decode(input)?;
        let meta = nacho_contracts::session::SessionMeta {
            id: req.id.clone(),
            title: req.title,
            parent_session_id: None,
            forked_from_seq: None,
            kind: nacho_contracts::session::SessionKind::Thread,
        };
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req.id, meta.clone());
        encode(&meta)
    }

    fn create_child_session(&self, input: Value) -> Result<Value, HostError> {
        let req: nacho_contracts::session::CreateChildSessionReq = decode(input)?;
        let meta = nacho_contracts::session::SessionMeta {
            id: req.id.clone(),
            title: req.title,
            parent_session_id: Some(req.parent_session_id),
            forked_from_seq: None,
            kind: nacho_contracts::session::SessionKind::Subagent,
        };
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req.id, meta.clone());
        encode(&meta)
    }

    fn get_session_meta(&self, input: Value) -> Result<Value, HostError> {
        let req: nacho_contracts::session::GetSessionReq = decode(input)?;
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&req.id)
            .cloned();
        encode(&nacho_contracts::session::GetSessionRes { session })
    }

    fn list_sessions(&self) -> Result<Value, HostError> {
        *self
            .list_session_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner()) += 1;
        {
            let mut fail = self
                .fail_next_session_list
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if *fail {
                *fail = false;
                return Err(HostError::new("unavailable", "list_sessions failed"));
            }
        }
        self.list_session_metas()
    }

    fn list_session_metas(&self) -> Result<Value, HostError> {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        encode(&nacho_contracts::session::ListSessionsRes { sessions })
    }

    fn profiles_call(&self, method: &str, input: Value) -> Result<Value, HostError> {
        self.profiles_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((method.to_owned(), input.clone()));
        match method {
            "resolve" => self.resolve_profile(input["name"].as_str().unwrap_or_default()),
            METHOD_STAGE_API_TURN => {
                let req: StageApiTurnReq = decode(input)?;
                Ok(json!({"model_config": {
                    "provider": PROFILES_SERVICE,
                    "model": format!("turn:{}:{}", req.session_id, req.turn_id),
                    "account_id": req.account_id
                }}))
            }
            "get" if input["name"] == "missing" => {
                Err(HostError::new("profile_not_found", "no profile named 'missing'"))
            }
            "get" => Ok(json!({"profile": {"name": input["name"]}})),
            "list" => Ok(json!({"profiles": []})),
            "create" => Ok(input),
            _ => Err(HostError::new("service_not_found", format!("profiles.{method}"))),
        }
    }

    fn resolve_profile(&self, name: &str) -> Result<Value, HostError> {
        if name == "missing" {
            return Err(HostError::new("profile_not_found", "no profile named 'missing'"));
        }
        let runtime_id = self
            .profile_runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned();
        let provider = self
            .profile_providers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
            .unwrap_or_else(|| "mock".to_owned());
        let mut res = json!({
            "model_config": {"provider": provider, "model": "default"},
            "supports_vision": false,
            "context_window": 200000
        });
        if let Some(runtime_id) = runtime_id {
            res["runtime_id"] = json!(runtime_id);
        }
        if let Some(binding) = self.profile_api_bindings.lock().unwrap().get(name) {
            res["api_binding"] = encode(binding)?;
        }
        let account = self
            .profile_accounts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned();
        if let Some(account) = account {
            res["model_config"]["account_id"] = json!(account);
        }
        Ok(res)
    }

    fn profiles_calls_to(&self, method: &str) -> Vec<Value> {
        self.profiles_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, input)| input.clone())
            .collect()
    }

    fn commands_call(&self, method: &str, input: Value) -> Value {
        let mut calls = self.commands_calls.lock().unwrap_or_else(|e| e.into_inner());
        calls.push((method.to_owned(), input));
        Value::Null
    }

    fn schedule_timer(&self, input: Value) -> Result<Value, HostError> {
        let req: ScheduleTimerReq = decode(input)?;
        self.timers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(req);
        Ok(Value::Null)
    }

    fn shell_call(&self, method: &str, input: Value) -> Result<Value, HostError> {
        self.shell_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((method.to_owned(), input));
        Ok(Value::Null)
    }

    fn transfer_holds(&self, input: &Value) -> Result<Value, HostError> {
        let from = input["from_session_id"].as_str().unwrap();
        let to = input["to_session_id"].as_str().unwrap();
        let kinds = input["kinds"].as_array();
        let mut holds = self.resp_holds.lock().unwrap();
        let moved = holds
            .entry(from.to_owned())
            .or_default()
            .extract_if(.., |hold| {
                kinds.is_none_or(|allowed| allowed.contains(&hold["kind"]))
            })
            .map(|mut hold| {
                hold["session_id"] = json!(to);
                hold
            })
            .collect::<Vec<_>>();
        holds.entry(to.to_owned()).or_default().extend(moved);
        Ok(Value::Null)
    }

    fn release_hold(&self, input: &Value) -> Result<Value, HostError> {
        let sid = input["session_id"].as_str().unwrap_or_default();
        let kind = input["kind"].as_str().unwrap_or_default();
        let id = input["id"].as_str().unwrap_or_default();
        let mut failing = self.fail_release.lock().unwrap_or_else(|e| e.into_inner());
        if failing.as_deref() == Some(id) {
            *failing = None;
            return Err(HostError::new(
                "release_failed",
                "injected hold release failure",
            ));
        }
        drop(failing);
        self.clear_resp_hold(sid, kind, id);
        Ok(json!({ "released": true }))
    }

    fn loop_turn_status(&self, input: &Value) -> Value {
        json!({
            "session_id": input["session_id"],
            "running": *self.loop_running.lock().unwrap_or_else(|e| e.into_inner()),
            "step": 0
        })
    }

    fn record_cancel(&self, svc: &str, input: Value) -> Result<Value, HostError> {
        self.cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((svc.to_owned(), input));
        Ok(Value::Null)
    }

    fn has_pending_background(&self, input: &Value) -> Result<Value, HostError> {
        let sid = input["session_id"].as_str().unwrap_or_default();
        self.pending_background_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(sid.to_owned());
        let entry = self
            .pending_background_jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(sid)
            .cloned();
        match entry {
            Some(mut val) => {
                if let Some(obj) = val.as_object_mut() {
                    obj.entry("session_id".to_owned())
                        .or_insert_with(|| json!(sid));
                }
                Ok(val)
            }
            None => Ok(json!({ "session_id": sid, "count": 0 })),
        }
    }

    fn record_steer(&self, input: Value) -> Result<Value, HostError> {
        self.loop_steers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(input);
        Ok(json!({ "queued": 1 }))
    }

    fn record_thread_runtime(&self, input: &Value) -> Value {
        let sid = input["session_id"].as_str().unwrap_or_default().to_owned();
        let rid = input["runtime_id"].as_str().unwrap_or_default().to_owned();
        self.thread_runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((sid, rid));
        Value::Null
    }

    fn effective_runtime_id(&self, sid: &str) -> String {
        self.thread_runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .rev()
            .find(|(s, _)| s == sid)
            .map(|(_, r)| r.clone())
            .unwrap_or_else(|| {
                self.default_runtime_id
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .unwrap_or_else(|| "local".to_owned())
            })
    }

    fn get_thread_runtime(&self, input: &Value) -> Value {
        let sid = input["session_id"].as_str().unwrap_or_default();
        let assigned = self
            .thread_runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .rev()
            .find(|(s, _)| s == sid)
            .map(|(_, r)| r.clone());
        json!({
            "session_id": sid,
            "runtime_id": self.effective_runtime_id(sid),
            "assigned_runtime_id": assigned
        })
    }

    fn record_unpin_compute(&self, input: &Value) -> Result<Value, HostError> {
        if let Some(sid) = input["session_id"].as_str() {
            self.unpin_compute_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(sid.to_owned());
        }
        if let Some(msg) = self
            .unpin_compute_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Err(HostError::new("unpin_failed", msg));
        }
        Ok(Value::Null)
    }

    fn record_cf_compute_clear(&self, input: &Value) -> Result<Value, HostError> {
        if let Some(sid) = input["session_id"].as_str() {
            self.cf_compute_clears
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(sid.to_owned());
        }
        Ok(Value::Null)
    }

    fn record_session_compute(&self, input: &Value) -> Value {
        let sid = input["session_id"].as_str().unwrap_or_default().to_owned();
        let pid = input["provider_id"].as_str().map(str::to_owned);
        self.session_computes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((sid, pid));
        Value::Null
    }

    fn record_compute_ensure(&self, input: &Value) -> Result<Value, HostError> {
        if *self.sandbox_not_ready.lock().unwrap_or_else(|e| e.into_inner()) {
            return Err(HostError::new("compute_unavailable", "sandbox is not ready"));
        }
        let sid = input["session_id"].as_str().unwrap_or("").to_owned();
        let provider_id = self
            .session_computes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .rev()
            .find(|(s, _)| s == &sid)
            .and_then(|(_, p)| p.clone())
            .unwrap_or_else(|| "cf-container".to_owned());
        let service = format!("service.compute.{}", provider_id.replace('-', "_"));
        self.sandbox_ensures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((provider_id.clone(), sid.clone()));
        self.native_compute_pins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(sid.clone(), provider_id.clone());
        let generation = self
            .sandbox_instance_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Ok(json!({
            "session_id": sid,
            "provider_id": provider_id,
            "service": service,
            "tier": "container",
            "generation": generation,
            "capabilities": ["workspace_files", "shell", "code_exec"],
        }))
    }

    fn list_test_runtimes(&self) -> Value {
        let default_id = self
            .default_runtime_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| "local".to_owned());
        json!({
            "runtimes": [
                {
                    "id": "local",
                    "plugin_id": "nacho.runtime.local",
                    "service": "service.runtime.local",
                    "label": "This machine",
                    "icon": "laptop",
                    "description": "test",
                    "readiness": "ready"
                },
                {
                    "id": "cloudflare",
                    "plugin_id": "nacho.runtime.cloudflare",
                    "service": "service.runtime.cloudflare",
                    "label": "Cloudflare",
                    "icon": "cloud",
                    "description": "test",
                    "readiness": "ready"
                }
            ],
            "default_runtime_id": default_id
        })
    }

    fn record_runtime_steer(&self, input: Value) -> Result<Value, HostError> {
        self.runtime_steers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(input);
        self.runtime_steer_reply
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| Err(HostError::new("service_not_found", "runtimes.steer")))
    }

    fn record_local_write(&self, input: Value) -> Result<Value, HostError> {
        self.local_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(input);
        Ok(json!({ "ok": true }))
    }

    fn record_clear(&self, service: &str, input: Value) -> Result<Value, HostError> {
        let session_id = input["session_id"].as_str().unwrap_or_default().to_owned();
        self.clears
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((service.to_owned(), input));
        if self.clear_busy.lock().unwrap().as_deref() == Some(service) {
            return Err(HostError::new("session_busy", "the conversation is busy"));
        }
        if self.clear_failure.lock().unwrap().as_deref() == Some(service) {
            return Err(HostError::new(
                "reset_failed",
                "could not clear conversation",
            ));
        }
        Ok(json!({ "session_id": session_id, "cleared": true }))
    }

    fn kv_delete(&self, input: Value) -> Result<Value, HostError> {
        let req: KvDeleteReq = decode(input)?;
        if self.fail_delete_key.lock().unwrap().as_deref() == Some(req.key.as_str()) {
            return Err(HostError::new("storage_error", "marker delete failed"));
        }
        self.kv
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(req.namespace, req.key));
        Ok(Value::Null)
    }

    fn deliver_post(&self, svc: &str, input: Value) -> Result<Value, HostError> {
        self.handler_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((svc.to_owned(), input.clone()));
        let hook = self
            .deliver_post_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(hook) = hook.as_ref() {
            return hook(&input);
        }
        drop(hook);
        self.handler_results
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .unwrap_or_else(|| Ok(json!({ "delivered": true })))
    }

    fn list_resp_holds(&self, input: &Value) -> Result<Value, HostError> {
        let sid = input["session_id"].as_str().unwrap_or_default();
        let holds = self
            .resp_holds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(sid)
            .cloned()
            .unwrap_or_default();
        Ok(json!({ "holds": holds }))
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input)?;
        let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let value = guard.get(&(req.namespace, req.key)).cloned();
        encode(&KvGetRes { value })
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let req: KvPutReq = decode(input)?;
        let mut failing = self.fail_put.lock().unwrap_or_else(|e| e.into_inner());
        if failing.as_deref() == Some(req.namespace.as_str()) {
            *failing = None;
            return Err(HostError::new("put_failed", "injected kv_put failure"));
        }
        self.kv
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((req.namespace, req.key), req.value);
        Ok(Value::Null)
    }

    fn kv_list(&self, input: Value) -> Result<Value, HostError> {
        let req: KvListReq = decode(input)?;
        let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let entries = guard
            .iter()
            .filter(|((ns, key), _)| ns == &req.namespace && key.starts_with(&req.prefix))
            .map(|((_, key), value)| KvEntry {
                key: key.clone(),
                value: value.clone(),
            })
            .collect();
        encode(&KvListRes { entries })
    }

    fn log_append(&self, input: Value) -> Result<Value, HostError> {
        let mut fail = self
            .fail_next_log_append
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *fail {
            *fail = false;
            return Err(HostError::new("append_failed", "injected log_append failure"));
        }
        drop(fail);
        let req: LogAppendReq = decode(input)?;
        let id = req.data.get("id").and_then(Value::as_str).unwrap_or("");
        self.mark(format!("append:{id}"));
        let mut guard = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        let list = guard.entry(req.stream).or_default();
        let cur = list.last().map_or(0, |e| e.seq);
        let seq = cur + 1;
        list.push(LogEntry {
            seq,
            data: req.data,
        });
        encode(&LogAppendRes { seq })
    }

    fn log_read(&self, input: Value) -> Result<Value, HostError> {
        *self
            .log_read_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner()) += 1;
        let req: LogReadReq = decode(input)?;
        let guard = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        let mut entries: Vec<LogEntry> = guard
            .get(&req.stream)
            .map(|list| {
                list.iter()
                    .filter(|e| e.seq > req.after_seq)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if let Some(limit) = req.limit {
            entries.truncate(limit);
        }
        encode(&LogReadRes { entries })
    }

    fn run_turn(&self, input: Value) -> Result<Value, HostError> {
        let expected = input
            .get("expected_runtime_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.turn_expected_runtimes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(expected);
        let req: RunTurnReq = decode(input)?;
        if self.effective_runtime_id(&req.session_id) == "cloudflare"
            && self
                .native_compute_pins
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&req.session_id)
        {
            return Err(HostError::new(
                "incompatible_compute_pin",
                "cloudflare loop cannot run with a native compute pin",
            ));
        }
        self.turn_reqs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(req);
        let res = self
            .turn_results
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .ok_or_else(|| HostError::new("no_turn", "no queued turn response"))??;
        encode(&res)
    }

    fn get_events(&self, input: &Value) -> Result<Value, HostError> {
        if *self.get_events_fails.lock().unwrap_or_else(|e| e.into_inner()) {
            return Err(HostError::new("unavailable", "get_events failed"));
        }
        let after = input["after_seq"].as_u64().unwrap_or(0);
        let limit = input["limit"].as_u64().map_or(usize::MAX, |n| n as usize);
        let limit = limit.min(self.get_events_page_limit.unwrap_or(usize::MAX));
        let events: Vec<Value> = self
            .session_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|e| e["seq"].as_u64().unwrap_or(0) > after)
            .take(limit)
            .cloned()
            .collect();
        Ok(json!({ "events": events }))
    }

    fn resume_turn(&self, input: Value) -> Result<Value, HostError> {
        let req: ResumeReq = decode(input)?;
        self.resume_reqs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(req);
        let res = self
            .turn_results
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .ok_or_else(|| HostError::new("no_turn", "no queued turn response"))??;
        encode(&res)
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            self.wait_at_barrier(&format!("{service}.{method}")).await;
            self.handle(service, method, input)
        })
    }

    fn emit<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<(), HostError>> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((topic.to_owned(), data));
        self.mark(format!("emit:{topic}"));
        Box::pin(async { Ok(()) })
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        Box::pin(async move {
            self.wait_at_barrier(&format!("topic:{topic}")).await;
            self.intercept(topic, data)
        })
    }

    fn now_ms(&self) -> i64 {
        self.now_ms
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unwrap_or(1_700_000_000_000)
    }

    fn spawn_wake(&self, room_id: String, session_id: String) {
        self.wakes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((room_id, session_id));
    }
}

impl FakeHost {
    fn codemode_admission_intercept(&self, mut reply: Value) -> Value {
        self.codemode_admission_calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(reply.clone());
        if let Some(tool) = self
            .codemode_admission_tool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            reply["direct_tool"] = json!(tool);
        }
        reply
    }

    fn intercept(&self, topic: &str, data: Value) -> Result<Value, HostError> {
        if topic == TOPIC_APPROVAL_CHECK {
            match &self.ops_submit {
                Some(hook) => hook(data),
                None => Ok(data),
            }
        } else if topic == dyna_session_contracts::TOPIC_PENDING_BACKGROUND_JOBS {
            self.has_pending_background(&data)
        } else if topic == crate::resp::TOPIC_REQUEST {
            let method = data.get("method").and_then(Value::as_str).unwrap_or("");
            let params = data.get("params").cloned().unwrap_or(Value::Null);
            match method {
                "hold" if params["kind"] == crate::resp::KIND_JOB => {
                    self.add_resp_hold(
                        params["session_id"].as_str().unwrap(),
                        params["kind"].as_str().unwrap(),
                        params["id"].as_str().unwrap(),
                        params["label"].as_str().unwrap(),
                    );
                    Ok(Value::Null)
                }
                "transfer" => self.transfer_holds(&params),
                "release" if self.release_passthrough.load(std::sync::atomic::Ordering::Relaxed) => Ok(data),
                "release" => self.release_hold(&params),
                "list" => self.list_resp_holds(&params),
                _ => Ok(data),
            }
        } else if topic == crate::profile::TOPIC_PROFILES_LOOKUP {
            let method = data
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            self.profiles_call(&method, data)
        } else if topic == dyna_session_contracts::TOPIC_CODEMODE_ADMISSION {
            Ok(self.codemode_admission_intercept(data))
        } else if topic == crate::manifest::TOPIC_WORKSPACE_PREPARE {
            self.workspace_prepares
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(data.clone());
            if let Some(msg) = self
                .workspace_prepare_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                Err(HostError::new("workspace_prepare_failed", msg))
            } else {
                Ok(data)
            }
        } else {
            Ok(data)
        }
    }
}

async fn owner_call(
    state: &RoomsState,
    host: &FakeHost,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    let meta = CallMeta {
        service: SERVICE,
        method,
    };
    api::dispatch(state, host, meta, input).await
}

async fn tool_call(
    state: &RoomsState,
    host: &FakeHost,
    session_id: &str,
    tool_name: &str,
    arguments: Value,
) -> InvokeToolRes {
    let meta = CallMeta {
        service: SERVICE,
        method: "invoke_tool",
    };
    decode(
        api::dispatch(
            state,
            host,
            meta,
            json!({
                "session_id": session_id,
                "tool_name": tool_name,
                "arguments": arguments
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap()
}

async fn set_active_turn(state: &RoomsState, host: &FakeHost, room_id: &str, session_id: &str, turn_id: &str) {
    let mut rt = load_session(state, host, room_id, session_id).await.unwrap();
    rt.value.active_turn = Some(ActiveTurn {
        turn_id: turn_id.to_owned(),
        started_at_ms: 100,
        start_feed_seq: 0,
        parked: false,
        steps_completed: 0,
        settlement: None,
    });
    rt.save(host).await.unwrap();
}

async fn setup_room(state: &RoomsState, host: &FakeHost) -> CreateRoomRes {
    decode(
        owner_call(
            state,
            host,
            "create_room",
            json!({"name": "dyna", "root_profile": "test"}),
        )
        .await
        .unwrap(),
    )
    .unwrap()
}

async fn start_child(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    name: &str,
    parent: &str,
) -> StartSessionRes {
    decode(
        owner_call(
            state,
            host,
            "owner_start_session",
            json!({"room_id": room_id, "name": name, "parent": parent, "profile": "test"}),
        )
        .await
        .unwrap(),
    )
    .unwrap()
}

#[tokio::test]
async fn room_creation_and_session_tree_start_move_close_and_depth() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let worker = start_child(&state, &host, room_id, "worker", &lead.session.id).await;
    assert_eq!((lead.depth, worker.depth), (2, 3));

    let moved: MoveSessionRes = decode(
        owner_call(
            &state,
            &host,
            "owner_move_session",
            json!({"room_id": room_id, "session_id": &worker.session.id, "new_parent": &created.root_session.id}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(moved.depth, 2);

    let cycle = owner_call(
        &state,
        &host,
        "owner_move_session",
        json!({"room_id": room_id, "session_id": &lead.session.id, "new_parent": &lead.session.id}),
    )
    .await
    .unwrap_err();
    assert_eq!(cycle.code, "tree_error");

    let root_close = owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({"room_id": room_id, "session_id": &created.root_session.id}),
    )
    .await
    .unwrap_err();
    assert_eq!(root_close.code, "tree_error");

    let _ = owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({"room_id": room_id, "session_id": &lead.session.id}),
    )
    .await
    .unwrap();
    let list: ListSessionsRes = decode(
        owner_call(&state, &host, "list_sessions", json!({"room_id": room_id}))
            .await
            .unwrap(),
    )
    .unwrap();
    let closed_lead = list.sessions.iter().find(|s| s.session.id == lead.session.id).unwrap();
    assert_eq!(closed_lead.session.state, SessionState::Closed);
}

#[tokio::test]
async fn post_mentions_chain_of_command_refusal_and_parent_escalation() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let worker = start_child(&state, &host, room_id, "worker", &lead.session.id).await;
    let _other = start_child(&state, &host, room_id, "other", &created.root_session.id).await;

    let refused = tool_call(
        &state,
        &host,
        &worker.session.id,
        "post",
        json!({"text": "hi other", "mentions": ["@other"]}),
    )
    .await;
    assert!(!refused.ok && refused.summary.contains("chain_refusal"));

    let mut room_tree = store::get_tree(&host, room_id).await.unwrap().unwrap();
    room_tree.sessions.get_mut(&lead.session.id).unwrap().box_state = BoxState::Failed;
    store::put_kv(&host, store::NS_TREE, &store::room_key(room_id), &room_tree).await.unwrap();

    let escalated = tool_call(
        &state,
        &host,
        &worker.session.id,
        "post",
        json!({"text": "need help", "mentions": ["@parent"]}),
    )
    .await;
    assert!(escalated.ok);
    let post: PostRes = serde_json::from_str(&escalated.output).unwrap();
    assert_eq!(post.delivered_to, vec![created.root_session.id.clone()]);
    let root_rt = load_session(&state, &host, room_id, &created.root_session.id).await.unwrap().value;
    assert_eq!(root_rt.open_deliveries[0].meant_for.as_deref(), Some(lead.session.id.as_str()));
    assert_eq!(root_rt.open_deliveries[0].why, "box failed");
}

#[tokio::test]
async fn mid_turn_steer_via_pre_model_injects_messages_and_live_context() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker = start_child(&state, &host, room_id, "worker", &created.root_session.id).await;
    set_active_turn(&state, &host, room_id, &worker.session.id, "turn_1").await;

    host.add_resp_hold(&worker.session.id, "shell_job", "job1", "cargo test");
    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "change direction", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();

    let updated = pre_model::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(worker.session.id.clone(), 1, 1, Vec::new()),
    )
    .await
    .unwrap();
    assert_eq!(updated.messages.len(), 2);
    assert!(updated.messages[0].content.contains("Contacts: you=worker"));
    assert!(updated.messages[0].content.contains("cargo test"));
    assert_eq!(
        updated.messages[1].content,
        "[Dyna] From the owner, in the room feed. Your final response goes to the owner in the feed.\n\nchange direction"
    );
    let rt_after = load_session(&state, &host, room_id, &worker.session.id).await.unwrap().value;
    assert_eq!(rt_after.open_deliveries[0].state, DeliveryState::Taken);

    let unchanged = pre_model::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(worker.session.id.clone(), 1, 2, Vec::new()),
    )
    .await
    .unwrap();
    assert!(unchanged.messages.is_empty());
}

#[tokio::test]
async fn run_turn_return_driven_settlement_replies_owed_and_waiting_notice() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead: StartSessionRes = decode(
        owner_call(
            &state,
            &host,
            "owner_start_session",
            json!({"room_id": room_id, "name": "lead", "parent": &created.root_session.id, "profile": "test", "brief": "ship feature"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    host.add_resp_hold(&lead.session.id, "shell_job", "j1", "build");
    host.turn_results
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(Ok(TurnRes {
            session_id: lead.session.id.clone(),
            turn_id: 1,
            step: 1,
            phase: LoopPhase::Completed {
                answer: "waiting on build".to_owned(),
            },
            steps_executed: 1,
        }));

    wake::wake_session(&state, &host, room_id, &lead.session.id).await.unwrap();
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    let notices: Vec<&FeedEntry> = feed
        .iter()
        .filter(|e| e.post.text.contains("waiting for 1 job"))
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].from, Principal::Engine);
    assert_eq!(notices[0].surface, Surface::Engine);
    assert!(notices[0].deliveries.is_empty());
    assert!(!feed.iter().any(|e| e.from == Principal::session(&lead.session.id)));
    let rt = load_session(&state, &host, room_id, &lead.session.id).await.unwrap().value;
    assert!(rt.active_turn.is_none());
    assert_eq!(rt.replies_owed.len(), 1);
    assert_eq!(rt.replies_owed[0].target, Some(Principal::Owner));
    host.clear_resp_hold(&lead.session.id, "shell_job", "j1");
    assert!(crate::resp::list_holds(&host, &lead.session.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn fail_closed_approval_without_dyna_ops_and_stamped_approval() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let actor = Principal::session(&lead.session.id);

    let err = api::check_approval(&host, "session.close", room_id, &actor, json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.code, "approval_required");

    let pending_host = FakeHost {
        ops_submit: Some(Box::new(|_| {
            Ok(json!({"operation": {"id": "op_9", "state": "pending"}}))
        })),
        ..FakeHost::default()
    };
    let pending = api::check_approval(&pending_host, "session.close", room_id, &actor, json!({}))
        .await
        .unwrap_err();
    assert_eq!(pending.code, "approval_pending");

    let approved_host = FakeHost {
        ops_submit: Some(Box::new(|_| {
            Ok(
                json!({"operation": {"id": "op_10", "state": "done", "result": {"ok": true, "output": {"closed": ["s1"]}}}}),
            )
        })),
        ..FakeHost::default()
    };
    let output = api::check_approval(&approved_host, "session.close", room_id, &actor, json!({}))
        .await
        .unwrap();
    assert_eq!(output, json!({"closed": ["s1"]}));

    let failed_host = FakeHost {
        ops_submit: Some(Box::new(|_| {
            Ok(
                json!({"operation": {"id": "op_11", "state": "failed", "result": {"ok": false, "summary": "no such session"}}}),
            )
        })),
        ..FakeHost::default()
    };
    let failed = api::check_approval(&failed_host, "session.close", room_id, &actor, json!({}))
        .await
        .unwrap_err();
    assert_eq!(failed.code, "approval_failed");
    assert_eq!(failed.message, "no such session");
}

#[tokio::test]
async fn startup_reconciliation_recovers_orphaned_working_turn_and_rewakes_pending() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let worker = start_child(&state, &host, room_id, "worker", &lead.session.id).await;
    set_active_turn(&state, &host, room_id, &worker.session.id, "orphan_1").await;

    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "ping lead", "mentions": ["@lead"]}),
    )
    .await
    .unwrap();
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    let recovered = wake::reconcile_startup(&state, &host).await.unwrap();
    assert_eq!(recovered, 1);
    assert!(load_session(&state, &host, room_id, &worker.session.id).await.unwrap().value.active_turn.is_none());
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert!(!feed.iter().any(|e| e.post.text.contains("turn failed")));
    assert!(feed.iter().any(|e| e.post.text.contains("Continue your open work until done or blocked")));
    let wakes = host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(wakes.iter().any(|(_, sid)| sid == &worker.session.id));
    assert!(wakes.iter().any(|(_, sid)| sid == &lead.session.id));
}

async fn link_call(
    state: &RoomsState,
    host: &FakeHost,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    let meta = CallMeta {
        service: SERVICE,
        method,
    };
    api::dispatch(state, host, meta, input).await
}

#[tokio::test]
async fn link_tool_requires_an_open_session() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker = start_child(&state, &host, room_id, "worker", &created.root_session.id).await;
    let tool_env = json!({
        "session_id": &worker.session.id,
        "room_id": room_id,
        "payload": {"tool_name": "session", "arguments": {"action": "list"}}
    });

    link_call(&state, &host, "link_tool", tool_env.clone())
        .await
        .unwrap();

    let _ = owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({"room_id": room_id, "session_id": &worker.session.id}),
    )
    .await
    .unwrap();
    assert_eq!(
        link_call(&state, &host, "link_tool", tool_env)
            .await
            .unwrap_err()
            .code,
        "unauthorized"
    );
}

#[tokio::test]
async fn non_owner_move_outside_subtree_refused_and_close_delivers_dropped_notice() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let worker = start_child(&state, &host, room_id, "worker", &lead.session.id).await;

    let move_up = tool_call(
        &state,
        &host,
        &lead.session.id,
        "session",
        json!({"action": "move", "session": &worker.session.id, "new_parent": &created.root_session.id}),
    )
    .await;
    assert!(!move_up.ok && move_up.summary.contains("forbidden"));

    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "undelivered msg", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();
    let _ = owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({"room_id": room_id, "session_id": &worker.session.id}),
    )
    .await
    .unwrap();
    let lead_rt = load_session(&state, &host, room_id, &lead.session.id).await.unwrap().value;
    assert_eq!(lead_rt.open_deliveries.len(), 1);
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert!(feed.iter().any(|e| e.post.text.contains("undelivered message")));
}

fn pre_model_payload(
    session_id: String,
    turn_id: u64,
    step: u32,
    messages: Vec<PreModelMessage>,
) -> PreModelPayload {
    PreModelPayload {
        session_id,
        turn_id,
        step,
        messages,
    }
}

#[tokio::test]
async fn pre_model_appends_only_the_new_delivery_once_per_step_and_keeps_earlier_messages() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker = start_child(&state, &host, room_id, "worker", &created.root_session.id).await;
    let prior = PreModelMessage {
        content: "from earlier interceptor".to_owned(),
        images: Vec::new(),
        attachments: Vec::new(),
        visible: false,
        expire_on_compact: false,
    };

    let first = pre_model::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(worker.session.id.clone(), 1, 1, vec![prior.clone()]),
    )
    .await
    .unwrap();
    assert_eq!(first.messages.len(), 2);
    assert_eq!(first.messages[0].content, "from earlier interceptor");
    assert!(first.messages[1].content.contains("Contacts: you=worker"));

    let unchanged = pre_model::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(worker.session.id.clone(), 1, 2, vec![prior.clone()]),
    )
    .await
    .unwrap();
    assert_eq!(unchanged.messages.len(), 1);

    let unknown = pre_model::on_pre_model_local(
        &state,
        &host,
        pre_model_payload("ses_unknown".to_owned(), 1, 1, vec![prior]),
    )
    .await
    .unwrap();
    assert_eq!(unknown.messages.len(), 1);
}

#[tokio::test]
async fn satellite_get_session_room_resolves() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;

    let found = api::dispatch(
        &state,
        &host,
        CallMeta {
            service: SERVICE,
            method: "get_session_room",
        },
        json!({"session_id": &created.root_session.id}),
    )
    .await
    .unwrap();
    assert_eq!(found["room_id"], created.room.id);

    let missing = api::dispatch(
        &state,
        &host,
        CallMeta {
            service: SERVICE,
            method: "get_session_room",
        },
        json!({"session_id": "ses_missing"}),
    )
    .await
    .unwrap();
    assert!(missing["room_id"].is_null());
}

#[tokio::test]
async fn post_notice_posts_a_notice() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let payload = json!({"room_id": room_id, "text": "hello notice"});

    let res: PostRes = decode(
        link_call(&state, &host, "post_notice", payload.clone())
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(res.seq >= 1);
}

#[tokio::test]
async fn handler_service_deliver_post_and_never_wakes() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;

    let started: StartSessionRes = decode(
        link_call(
            &state,
            &host,
            "start_session",
            json!({
                "room_id": room_id,
                "name": "wf-run",
                "parent": &created.root_session.id,
                "profile": "test",
                "handler_service": "service.dyna_workflows",
                "handler_owner": "dyna.workflows",
                "parent_only_messaging": true,
                "brief": "should not wake"
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(started.session.handler_service.as_deref(), Some("service.dyna_workflows"));
    assert_eq!(started.session.handler_owner.as_deref(), Some("dyna.workflows"));
    assert!(host.wakes.lock().unwrap().is_empty());

    host.handler_results.lock().unwrap().push_back(Ok(json!({ "delivered": true })));
    let _ = owner_call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "hi", "mentions": ["@wf-run"]})).await.unwrap();
    let rt1 = load_session(&state, &host, room_id, &started.session.id).await.unwrap().value;
    assert_eq!(rt1.open_deliveries[0].state, DeliveryState::Read);
    assert_eq!(host.handler_calls.lock().unwrap()[0].1["handler_owner"], "dyna.workflows");

    host.handler_results.lock().unwrap().push_back(Ok(json!({ "delivered": false })));
    let _ = owner_call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "idle", "mentions": ["@wf-run"]})).await.unwrap();
    let rt2 = load_session(&state, &host, room_id, &started.session.id).await.unwrap().value;
    assert_eq!(rt2.open_deliveries[1].state, DeliveryState::Pending);
    assert!(host.wakes.lock().unwrap().is_empty());
    wake::wake_session(&state, &host, room_id, &started.session.id).await.unwrap();
    assert!(host.turn_reqs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn parent_only_messaging_and_isolated_context_behavior() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let sibling = start_child(&state, &host, room_id, "sib", &created.root_session.id).await;

    let worker: StartSessionRes = decode(
        link_call(
            &state,
            &host,
            "start_session",
            json!({
                "room_id": room_id,
                "name": "worker",
                "parent": &created.root_session.id,
                "profile": "test",
                "parent_only_messaging": true,
                "isolated_context": true
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    host.add_resp_hold(&worker.session.id, "child", "h1", "sub");

    let pre = pre_model::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(worker.session.id.clone(), 1, 0, Vec::new()),
    )
    .await
    .unwrap();
    assert!(pre.messages.is_empty());

    let res = tool_call(&state, &host, &worker.session.id, "post", json!({"text": "yo", "mentions": [&sibling.session.name]})).await;
    assert!(!res.ok);
    let ok = tool_call(&state, &host, &worker.session.id, "post", json!({"text": "done", "mentions": [&created.root_session.name]})).await;
    assert!(ok.ok);
}

#[tokio::test]
async fn step_budget_pause_resume_steer_and_session_events() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker: StartSessionRes = decode(
        link_call(
            &state,
            &host,
            "start_session",
            json!({"room_id": room_id, "name": "worker", "parent": &created.root_session.id, "profile": "test", "brief": "go", "step_budget": 1}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let sid = worker.session.id;

    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: 1,
        step: 1,
        phase: LoopPhase::PendingModel,
        steps_executed: 1,
    }));
    host.turn_results.lock().unwrap().push_back(Ok(TurnRes {
        session_id: sid.clone(),
        turn_id: 1,
        step: 2,
        phase: LoopPhase::Completed { answer: "finished".to_owned() },
        steps_executed: 1,
    }));

    wake::wake_session(&state, &host, room_id, &sid).await.unwrap();
    assert_eq!(host.turn_reqs.lock().unwrap()[0].step_budget, Some(1));
    assert_eq!(host.resume_reqs.lock().unwrap()[0].step_budget, Some(1));
    let events = host.events.lock().unwrap().clone();
    assert_eq!(events.iter().filter(|(t, _)| t == TOPIC_SESSION_STEP).count(), 2);
    let settled = events.iter().find(|(t, _)| t == TOPIC_SESSION_TURN_SETTLED).unwrap();
    assert_eq!(settled.1["outcome"], "completed");
    assert_eq!(settled.1["final_text"], "finished");

    set_active_turn(&state, &host, room_id, &sid, "t_steer").await;
    let steered: SteerSessionRes = decode(
        link_call(&state, &host, "steer_session", json!({"room_id": room_id, "session_id": &sid, "text": "focus"}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(steered.queued);
    let stepped = pre_model::on_pre_model_local(&state, &host, pre_model_payload(sid.clone(), 9, 1, Vec::new()))
        .await
        .unwrap();
    assert!(stepped.messages.iter().any(|m| m.content == "focus" && m.visible));
    assert!(host.loop_steers.lock().unwrap().is_empty());
}

#[tokio::test]
async fn set_session_paused_parks_and_resumes() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker = start_child(&state, &host, room_id, "w", &created.root_session.id).await;
    let sid = worker.session.id;

    set_active_turn(&state, &host, room_id, &sid, "t_park").await;
    let mut rt = load_session(&state, &host, room_id, &sid).await.unwrap();
    rt.value.active_turn.as_mut().unwrap().parked = true;
    rt.save(&host).await.unwrap();
    drop(rt);

    let paused: SetSessionPausedRes = decode(
        link_call(&state, &host, "set_session_paused", json!({"room_id": room_id, "session_id": &sid, "paused": true}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(paused.paused && !paused.resumed);
    wake::wake_session(&state, &host, room_id, &sid).await.unwrap();
    assert!(host.resume_reqs.lock().unwrap().is_empty());

    let unpaused: SetSessionPausedRes = decode(
        link_call(&state, &host, "set_session_paused", json!({"room_id": room_id, "session_id": &sid, "paused": false}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!unpaused.paused && unpaused.resumed);
}

async fn claim_pending_as_orphan(state: &RoomsState, host: &FakeHost, room_id: &str, session_id: &str, turn_id: &str) {
    let mut rt = load_session(state, host, room_id, session_id).await.unwrap();
    for d in &mut rt.value.open_deliveries {
        if d.state == DeliveryState::Pending {
            d.state = DeliveryState::Taken;
            d.turn = Some(turn_id.to_owned());
        }
    }
    rt.value.active_turn = Some(ActiveTurn {
        turn_id: turn_id.to_owned(),
        started_at_ms: 100,
        start_feed_seq: 0,
        parked: false,
        steps_completed: 0,
        settlement: None,
    });
    rt.save(host).await.unwrap();
}

#[tokio::test]
async fn reconcile_startup_recovers_unposted_orphan_without_replaying_and_wakes() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;

    let _ = owner_call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "hello"}))
        .await
        .unwrap();
    claim_pending_as_orphan(&state, &host, room_id, root_id, "orphan_unposted").await;
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    let recovered = wake::reconcile_startup(&state, &host).await.unwrap();
    assert_eq!(recovered, 1);

    let rt = load_session(&state, &host, room_id, root_id).await.unwrap().value;
    assert!(rt.active_turn.is_none());
    assert_eq!(rt.open_deliveries.len(), 2);
    assert_eq!(rt.open_deliveries[0].state, DeliveryState::Read);
    assert_eq!(rt.open_deliveries[1].surface, Surface::Engine);
    assert_eq!(rt.open_deliveries[1].state, DeliveryState::Pending);
    assert_eq!(rt.replies_owed.len(), 1);

    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert!(!feed.iter().any(|e| e.post.text.contains("turn failed")));
    assert!(feed.iter().any(|e| e.from == Principal::Engine && e.post.text.contains("Continue your open work until done or blocked")));
    let wakes = host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(wakes, vec![(room_id.clone(), root_id.clone())]);
}

#[tokio::test]
async fn reconcile_startup_posted_orphan_marks_read_and_does_not_rewake() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;

    let _ = owner_call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "hello"}))
        .await
        .unwrap();
    claim_pending_as_orphan(&state, &host, room_id, root_id, "orphan_posted").await;
    let post_in = PostInput {
        room_id: room_id.clone(),
        from: Principal::session(root_id),
        surface: Surface::Feed,
        req: PostReq {
            text: "already answered".to_owned(),
            mentions: Vec::new(),
            reply_to: String::new(),
            end_turn: false,
            forward: None,
            client_id: None,
            paths: Vec::new(),
            attachments: Vec::new(),
        },
    };
    ops::post_message(&state, &host, post_in).await.unwrap();
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    let recovered = wake::reconcile_startup(&state, &host).await.unwrap();
    assert_eq!(recovered, 1);

    let rt = load_session(&state, &host, room_id, root_id).await.unwrap().value;
    assert!(rt.active_turn.is_none());
    assert!(rt.replies_owed.is_empty());
    assert_eq!(rt.open_deliveries.len(), 1);
    assert_eq!(rt.open_deliveries[0].state, DeliveryState::Read);
    assert!(host.wakes.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert!(!feed.iter().any(|e| e.from == Principal::Engine));
}

#[tokio::test]
async fn reconcile_startup_posted_orphan_with_unsatisfied_reply_rewakes_without_redelivering() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;
    let _lead = start_child(&state, &host, room_id, "lead", root_id).await;

    let _ = owner_call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "do work"}))
        .await
        .unwrap();
    claim_pending_as_orphan(&state, &host, room_id, root_id, "orphan_partial").await;
    let post_in = PostInput {
        room_id: room_id.clone(),
        from: Principal::session(root_id),
        surface: Surface::Feed,
        req: PostReq {
            text: "delegating".to_owned(),
            mentions: vec!["@lead".to_owned()],
            reply_to: String::new(),
            end_turn: false,
            forward: None,
            client_id: None,
            paths: Vec::new(),
            attachments: Vec::new(),
        },
    };
    ops::post_message(&state, &host, post_in).await.unwrap();
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    let recovered = wake::reconcile_startup(&state, &host).await.unwrap();
    assert_eq!(recovered, 1);

    let rt = load_session(&state, &host, room_id, root_id).await.unwrap().value;
    assert!(rt.active_turn.is_none());
    assert_eq!(rt.replies_owed.len(), 1);
    assert_eq!(rt.replies_owed[0].target, Some(Principal::Owner));
    assert_eq!(rt.open_deliveries[0].state, DeliveryState::Read);
    assert!(rt.open_deliveries.iter().any(|d| d.surface == Surface::Engine && d.state == DeliveryState::Pending && d.wake));
    let wakes = host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(wakes.iter().any(|(_, sid)| sid == root_id));
}

mod account_switch;
mod client_id;
mod close_races;
mod close_wake;
mod commands;
mod dm_home;
mod escalate_replies;
mod failed_turn_wake;
mod feed_tail;
mod fold;
mod forward;
mod input_batching;
mod input_frame;
mod interrupt_pending;
mod lifecycle;
mod model_limits;
mod owner_pending;
mod room_settings;
mod sandbox_close;
mod screens_api;
mod start_brief_failed_turn;
mod steer_during_tool_call;
mod stopped_turn;
mod superseded_notices;
mod turn_redraw;
mod waiting_notice;
mod waiting_owed;
mod wake_false;
