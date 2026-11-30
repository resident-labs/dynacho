use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use dyna_room::types::{BoxState, DeliveryState, Principal, SessionState, Surface};
use nacho_contracts::agent::{
    LoopPhase, PreModelMessage, PreModelPayload, PreModelPhase, ResumeReq, RunTurnReq, TurnRes,
};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvConflict, KvGetReq, KvGetRes, LogAppendReq, LogAppendRes,
    LogEntry, LogReadReq, LogReadRes,
};
use nacho_contracts::tools::InvokeToolRes;
use serde_json::{Value, json};

use crate::api::{self, CallMeta, RoomsState};
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::link;
use crate::manifest::{OPS_SERVICE, SERVICE, TOPIC_SESSION_STEP, TOPIC_SESSION_TURN_SETTLED};
use crate::models::{ActiveTurn, BridgePreModelRes, RoomsConfig};
use crate::ops::{
    self, CreateRoomRes, ListSessionsRes, MoveSessionRes, PostInput, PostReq, PostRes,
    SetSessionPausedRes, StartSessionRes, SteerSessionRes,
};
use crate::store;
use crate::wake;

type OpsSubmitFn = Box<dyn Fn(Value) -> Result<Value, HostError> + Send + Sync>;

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    logs: Mutex<BTreeMap<String, Vec<LogEntry>>>,
    resp_holds: Mutex<BTreeMap<String, Vec<Value>>>,
    turn_results: Mutex<VecDeque<Result<TurnRes, HostError>>>,
    turn_reqs: Mutex<Vec<RunTurnReq>>,
    resume_reqs: Mutex<Vec<ResumeReq>>,
    loop_steers: Mutex<Vec<Value>>,
    wakes: Mutex<Vec<(String, String)>>,
    steers: Mutex<Vec<(String, String)>>,
    events: Mutex<Vec<(String, Value)>>,
    handler_calls: Mutex<Vec<(String, Value)>>,
    handler_results: Mutex<VecDeque<Result<Value, HostError>>>,
    ops_submit: Option<OpsSubmitFn>,
}

impl FakeHost {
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
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_batch") => self.kv_batch(input),
            (services::STORAGE, "log_append") => self.log_append(input),
            (services::STORAGE, "log_read") => self.log_read(input),
            (services::RUNTIMES, "run_turn") | (services::LOOP, "run_turn") => self.run_turn(input),
            (services::RUNTIMES, "resume") | (services::LOOP, "resume") => self.resume_turn(input),
            (services::LOOP, "steer") => {
                self.loop_steers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(input);
                Ok(json!({ "queued": 1 }))
            }
            (svc, "deliver_post") => {
                self.handler_calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((svc.to_owned(), input));
                self.handler_results
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pop_front()
                    .unwrap_or_else(|| Ok(json!({ "delivered": true })))
            }
            (crate::resp::SERVICE, "list") => {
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
            (OPS_SERVICE, "op_submit") => match &self.ops_submit {
                Some(hook) => hook(input),
                None => Err(HostError::new("service_not_found", format!("{service}.{method}"))),
            },
            _ => Err(HostError::new("service_not_found", format!("{service}.{method}"))),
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

    fn kv_batch(&self, input: Value) -> Result<Value, HostError> {
        let req: KvBatchReq = decode(input)?;
        let mut guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = guard.clone();
        let mut versions = Vec::with_capacity(req.ops.len());
        let mut conflicts = Vec::new();
        for op in req.ops {
            apply_kv_op(&mut next, op, &mut versions, &mut conflicts);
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

    fn log_append(&self, input: Value) -> Result<Value, HostError> {
        let req: LogAppendReq = decode(input)?;
        let mut guard = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        let list = guard.entry(req.stream).or_default();
        let cur = list.last().map_or(0, |e| e.seq);
        if let Some(exp) = req.expected_seq
            && exp != cur
        {
            return Err(HostError::new("seq_conflict", "log expected_seq mismatch"));
        }
        let seq = cur + 1;
        list.push(LogEntry {
            seq,
            data: req.data,
        });
        encode(&LogAppendRes { seq })
    }

    fn log_read(&self, input: Value) -> Result<Value, HostError> {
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
        let req: RunTurnReq = decode(input)?;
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
        let res = self.handle(service, method, input);
        Box::pin(async move { res })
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
        Box::pin(async { Ok(()) })
    }

    fn now_ms(&self) -> i64 {
        1_700_000_000_000
    }

    fn spawn_wake(&self, room_id: String, session_id: String) -> bool {
        self.wakes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((room_id, session_id));
        true
    }

    fn spawn_steer(&self, room_id: String, session_id: String) -> bool {
        self.steers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((room_id, session_id));
        true
    }
}

fn apply_kv_op(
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

async fn owner_call(
    state: &RoomsState,
    host: &FakeHost,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    let meta = CallMeta {
        caller: Some("dyna.owner"),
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
        caller: Some("nacho.tools.core"),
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

async fn set_active_turn(host: &FakeHost, session_id: &str, turn_id: &str) {
    let mut rt = store::get_sess(host, session_id).await.unwrap();
    rt.value.active_turn = Some(ActiveTurn {
        turn_id: turn_id.to_owned(),
        started_at_ms: 100,
        start_feed_seq: 0,
        post_ids: Vec::new(),
        ended_posts: Vec::new(),
        parked: false,
        steps_completed: 0,
    });
    let op = store::put_op(store::NS_SESS, store::sess_key(session_id), &rt.value, Some(rt.version))
        .unwrap();
    store::commit_batch(host, vec![op]).await.unwrap();
}

async fn setup_room(state: &RoomsState, host: &FakeHost) -> CreateRoomRes {
    decode(
        owner_call(state, host, "create_room", json!({"name": "dyna"}))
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
            json!({"room_id": room_id, "name": name, "parent": parent}),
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

    let mut tree_v = store::get_tree(&host, room_id).await.unwrap().unwrap();
    tree_v.value.sessions.get_mut(&lead.session.id).unwrap().box_state = BoxState::Failed;
    let op = store::put_op(store::NS_TREE, store::room_key(room_id), &tree_v.value, Some(tree_v.version)).unwrap();
    store::commit_batch(&host, vec![op]).await.unwrap();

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
    let root_rt = store::get_sess(&host, &created.root_session.id).await.unwrap().value;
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
    set_active_turn(&host, &worker.session.id, "turn_1").await;

    host.add_resp_hold(&worker.session.id, "shell_job", "job1", "cargo test");
    let _ = owner_call(
        &state,
        &host,
        "owner_post",
        json!({"room_id": room_id, "text": "change direction", "mentions": ["@worker"]}),
    )
    .await
    .unwrap();

    let updated = wake::on_pre_model_bridge(
        &state,
        &host,
        pre_model_payload(worker.session.id.clone(), 1, 1, Vec::new()),
    )
    .await
    .unwrap();
    assert_eq!(updated.append.len(), 2);
    assert!(updated.append[0].content.contains("Contacts: you=worker"));
    assert!(updated.append[0].content.contains("cargo test"));
    assert_eq!(updated.append[1].content, "change direction");
    let rt_after = store::get_sess(&host, &worker.session.id).await.unwrap().value;
    assert_eq!(rt_after.open_deliveries[0].state, DeliveryState::Taken);

    let unchanged = wake::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(worker.session.id.clone(), 1, 2, Vec::new()),
    )
    .await
    .unwrap();
    assert!(unchanged.append.is_empty());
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
            json!({"room_id": room_id, "name": "lead", "parent": &created.root_session.id, "brief": "ship feature"}),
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
    assert!(feed.iter().any(|e| e.post.text.contains("waiting for 1 job")));
    assert!(store::get_sess(&host, &lead.session.id).await.unwrap().value.active_turn.is_none());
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
            Ok(json!({"operation": {"id": "op_10", "state": "done"}}))
        })),
        ..FakeHost::default()
    };
    api::check_approval(&approved_host, "session.close", room_id, &actor, json!({}))
        .await
        .unwrap();
}

#[tokio::test]
async fn startup_reconciliation_recovers_orphaned_working_turn_and_rewakes_pending() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let lead = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let worker = start_child(&state, &host, room_id, "worker", &lead.session.id).await;
    set_active_turn(&host, &worker.session.id, "orphan_1").await;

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
    assert!(store::get_sess(&host, &worker.session.id).await.unwrap().value.active_turn.is_none());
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

#[tokio::test]
async fn link_entrypoints_require_dyna_link_caller_and_open_session() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker = start_child(&state, &host, room_id, "worker", &created.root_session.id).await;
    let pre_env = json!({
        "session_id": &worker.session.id,
        "room_id": room_id,
        "payload": {"session_id": "spoofed_other", "turn_id": 1, "step": 0}
    });

    assert_eq!(
        link_call(&state, &host, None, "link_pre_model", pre_env.clone())
            .await
            .unwrap_err()
            .code,
        "forbidden"
    );
    assert_eq!(
        link_call(&state, &host, Some("evil.plugin"), "link_tool", pre_env.clone())
            .await
            .unwrap_err()
            .code,
        "forbidden"
    );
    let pre: BridgePreModelRes = decode(
        link_call(&state, &host, Some(link::PLUGIN_ID), "link_pre_model", pre_env.clone())
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(pre.append.len(), 1);
    assert!(pre.append[0].content.contains("Contacts: you=worker"));

    let _ = owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({"room_id": room_id, "session_id": &worker.session.id}),
    )
    .await
    .unwrap();
    assert_eq!(
        link_call(&state, &host, Some(link::PLUGIN_ID), "link_pre_model", pre_env)
            .await
            .unwrap_err()
            .code,
        "unauthorized"
    );
}

async fn assert_forbidden(
    state: &RoomsState,
    host: &FakeHost,
    caller: Option<&str>,
    method: &str,
    input: Value,
) {
    let err = api::dispatch(
        state,
        host,
        CallMeta {
            caller,
            service: SERVICE,
            method,
        },
        input,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "forbidden");
}

#[tokio::test]
async fn caller_id_enforced_for_owner_and_tool_entrypoints() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    assert_forbidden(&state, &host, Some("evil.plugin"), "create_room", json!({"name": "x"})).await;
    assert_forbidden(&state, &host, None, "create_room", json!({"name": "x"})).await;
    assert_forbidden(
        &state,
        &host,
        None,
        "invoke_tool",
        json!({"session_id": "s1", "tool_name": "post", "arguments": {"text": "hi"}}),
    )
    .await;
    assert_forbidden(&state, &host, None, "list_rooms", json!({})).await;
    assert_forbidden(&state, &host, Some("dyna.unknown"), "list_rooms", json!({})).await;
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
    let lead_rt = store::get_sess(&host, &lead.session.id).await.unwrap().value;
    assert_eq!(lead_rt.open_deliveries.len(), 1);
    let feed = store::read_feed(&host, room_id, 0, None).await.unwrap();
    assert!(feed.iter().any(|e| e.post.text.contains("undelivered message")));
}

#[tokio::test]
async fn feed_seq_conflict_reconciles_without_bricking_room() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;

    let stale_entry = crate::models::FeedEntry {
        id: "evt_orphan".to_owned(),
        seq: 1,
        from: Principal::Owner,
        surface: dyna_room::types::Surface::Feed,
        post: dyna_room::types::PostCreated {
            text: "orphaned prior append".to_owned(),
            home: dyna_room::types::Conversation::Feed,
            mentions: Vec::new(),
            context: String::new(),
            spoken: false,
            source: None,
            hook: String::new(),
        },
        created_at_ms: 1,
    };
    let _ = store::append_feed(&host, room_id, &stale_entry, 0).await.unwrap();

    let posted: PostRes = decode(
        owner_call(
            &state,
            &host,
            "owner_post",
            json!({"room_id": room_id, "text": "after orphan"}),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(posted.seq, 2);
    let meta = store::get_meta(&host, room_id).await.unwrap().unwrap().value;
    assert_eq!(meta.feed_seq, 2);
}

fn pre_model_payload(
    session_id: String,
    turn_id: u64,
    step: u32,
    append: Vec<PreModelMessage>,
) -> PreModelPayload {
    PreModelPayload {
        session_id,
        turn_id,
        step,
        phase: PreModelPhase::BeforeStep,
        head_system_prompt: None,
        base_system_prompt: None,
        append,
        kv_ops: Vec::new(),
    }
}

#[tokio::test]
async fn bridge_pre_model_does_not_duplicate_prior_append() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker = start_child(&state, &host, room_id, "worker", &created.root_session.id).await;
    let prior = PreModelMessage {
        content: "from earlier interceptor".to_owned(),
        images: Vec::new(),
        visible: false,
    };

    let first = wake::on_pre_model_bridge(
        &state,
        &host,
        pre_model_payload(worker.session.id.clone(), 1, 1, vec![prior.clone()]),
    )
    .await
    .unwrap();
    assert_eq!(first.append.len(), 1);
    assert!(!first.append[0].content.contains("from earlier interceptor"));

    let unchanged = wake::on_pre_model_bridge(
        &state,
        &host,
        pre_model_payload(worker.session.id.clone(), 1, 2, vec![prior.clone()]),
    )
    .await
    .unwrap();
    assert!(unchanged.append.is_empty());

    let unknown = wake::on_pre_model_bridge(
        &state,
        &host,
        pre_model_payload("ses_unknown".to_owned(), 1, 1, vec![prior]),
    )
    .await
    .unwrap();
    assert!(unknown.append.is_empty());
}

#[tokio::test]
async fn local_pre_model_defers_state_to_kv_ops_and_skips_before_finish() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker = start_child(&state, &host, room_id, "worker", &created.root_session.id).await;
    let before = store::get_sess(&host, &worker.session.id).await.unwrap();

    let mut finish = pre_model_payload(worker.session.id.clone(), 1, 1, Vec::new());
    finish.phase = PreModelPhase::BeforeFinish;
    let skipped = wake::on_pre_model_local(&state, &host, finish).await.unwrap();
    assert!(skipped.append.is_empty());
    assert!(skipped.kv_ops.is_empty());

    let first = wake::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(worker.session.id.clone(), 1, 1, Vec::new()),
    )
    .await
    .unwrap();
    assert_eq!(first.append.len(), 1);
    assert!(!first.append[0].visible);
    assert_eq!(first.kv_ops.len(), 1);
    let after = store::get_sess(&host, &worker.session.id).await.unwrap();
    assert_eq!(after.version, before.version);
    assert!(after.value.last_context.is_empty());
}

#[tokio::test]
async fn satellite_get_session_room_resolves_and_enforces_caller() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;

    let found = api::dispatch(
        &state,
        &host,
        CallMeta {
            caller: Some("dyna.context"),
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
            caller: Some("dyna.context"),
            service: SERVICE,
            method: "get_session_room",
        },
        json!({"session_id": "ses_missing"}),
    )
    .await
    .unwrap();
    assert!(missing["room_id"].is_null());

    let denied = api::dispatch(
        &state,
        &host,
        CallMeta {
            caller: Some("other.plugin"),
            service: SERVICE,
            method: "get_session_room",
        },
        json!({"session_id": &created.root_session.id}),
    )
    .await
    .unwrap_err();
    assert_eq!(denied.code, "forbidden");
}

#[tokio::test]
async fn post_notice_allows_checkins_and_github_and_denies_others() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let payload = json!({"room_id": room_id, "text": "hello notice"});

    for denied in [None, Some("evil.plugin")] {
        let err = link_call(&state, &host, denied, "post_notice", payload.clone())
            .await
            .unwrap_err();
        assert_eq!(err.code, "forbidden");
    }
    for allowed in [Some("dyna.checkins"), Some("dyna.github"), Some("dyna.workflows")] {
        let res: PostRes = decode(
            link_call(&state, &host, allowed, "post_notice", payload.clone())
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(res.seq >= 1);
    }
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
            Some("dyna.workflows"),
            "start_session",
            json!({
                "room_id": room_id,
                "name": "wf-run",
                "parent": &created.root_session.id,
                "handler_service": "service.dyna_workflows",
                "handler_owner": "spoofed.plugin",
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
    let rt1 = store::get_sess(&host, &started.session.id).await.unwrap();
    assert_eq!(rt1.value.open_deliveries[0].state, DeliveryState::Read);
    assert_eq!(host.handler_calls.lock().unwrap()[0].1["handler_owner"], "dyna.workflows");

    host.handler_results.lock().unwrap().push_back(Ok(json!({ "delivered": false })));
    let _ = owner_call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "idle", "mentions": ["@wf-run"]})).await.unwrap();
    let rt2 = store::get_sess(&host, &started.session.id).await.unwrap();
    assert_eq!(rt2.value.open_deliveries[1].state, DeliveryState::Pending);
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
            Some("dyna.workflows"),
            "start_session",
            json!({
                "room_id": room_id,
                "name": "worker",
                "parent": &created.root_session.id,
                "parent_only_messaging": true,
                "isolated_context": true
            }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    host.add_resp_hold(&worker.session.id, "child", "h1", "sub");

    let pre = wake::on_pre_model_local(
        &state,
        &host,
        pre_model_payload(worker.session.id.clone(), 1, 0, Vec::new()),
    )
    .await
    .unwrap();
    assert!(pre.append.is_empty());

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
            Some("dyna.workflows"),
            "start_session",
            json!({"room_id": room_id, "name": "worker", "parent": &created.root_session.id, "brief": "go", "step_budget": 1}),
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

    set_active_turn(&host, &sid, "t_steer").await;
    let steered: SteerSessionRes = decode(
        link_call(&state, &host, Some("dyna.workflows"), "steer_session", json!({"room_id": room_id, "session_id": &sid, "text": "focus"}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(steered.queued);
    wake::steer_local_session(&state, &host, room_id, &sid).await.unwrap();
    assert_eq!(host.loop_steers.lock().unwrap()[0]["prompt"], "focus");
}

#[tokio::test]
async fn set_session_paused_parks_and_resumes_and_caller_policy_fails_closed() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let worker = start_child(&state, &host, room_id, "w", &created.root_session.id).await;
    let sid = worker.session.id;

    set_active_turn(&host, &sid, "t_park").await;
    let mut rt = store::get_sess(&host, &sid).await.unwrap();
    rt.value.active_turn.as_mut().unwrap().parked = true;
    let op = store::put_op(store::NS_SESS, store::sess_key(&sid), &rt.value, Some(rt.version)).unwrap();
    store::commit_batch(&host, vec![op]).await.unwrap();

    let paused: SetSessionPausedRes = decode(
        link_call(&state, &host, Some("dyna.workflows"), "set_session_paused", json!({"room_id": room_id, "session_id": &sid, "paused": true}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(paused.paused && !paused.resumed);
    wake::wake_session(&state, &host, room_id, &sid).await.unwrap();
    assert!(host.resume_reqs.lock().unwrap().is_empty());

    let unpaused: SetSessionPausedRes = decode(
        link_call(&state, &host, Some("dyna.workflows"), "set_session_paused", json!({"room_id": room_id, "session_id": &sid, "paused": false}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!unpaused.paused && unpaused.resumed);

    for method in ["start_session", "close_session", "steer_session", "set_session_paused"] {
        for bad in [None, Some("dyna.goals"), Some("evil.plugin")] {
            let err = link_call(&state, &host, bad, method, json!({})).await.unwrap_err();
            assert_eq!(err.code, "forbidden");
        }
    }
}

async fn claim_pending_as_orphan(host: &FakeHost, session_id: &str, turn_id: &str) {
    let mut rt = store::get_sess(host, session_id).await.unwrap();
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
        post_ids: Vec::new(),
        ended_posts: Vec::new(),
        parked: false,
        steps_completed: 0,
    });
    let op = store::put_op(store::NS_SESS, store::sess_key(session_id), &rt.value, Some(rt.version))
        .unwrap();
    store::commit_batch(host, vec![op]).await.unwrap();
}

#[tokio::test]
async fn reconcile_startup_recovers_unposted_orphan_requeues_inputs_and_wakes() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let root_id = &created.root_session.id;

    let _ = owner_call(&state, &host, "owner_post", json!({"room_id": room_id, "text": "hello"}))
        .await
        .unwrap();
    claim_pending_as_orphan(&host, root_id, "orphan_unposted").await;
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    let recovered = wake::reconcile_startup(&state, &host).await.unwrap();
    assert_eq!(recovered, 1);

    let rt = store::get_sess(&host, root_id).await.unwrap().value;
    assert!(rt.active_turn.is_none());
    assert_eq!(rt.open_deliveries.len(), 2);
    assert!(rt.open_deliveries.iter().all(|d| d.state == DeliveryState::Pending && d.wake && d.turn.is_none()));
    assert_eq!(rt.open_deliveries[1].surface, Surface::Engine);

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
    claim_pending_as_orphan(&host, root_id, "orphan_posted").await;
    let post_in = PostInput {
        room_id: room_id.clone(),
        from: Principal::session(root_id),
        surface: Surface::Feed,
        req: PostReq {
            text: "already answered".to_owned(),
            mentions: Vec::new(),
            reply_to: String::new(),
            end_turn: false,
        },
    };
    ops::post_message(&state, &host, post_in).await.unwrap();
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    let recovered = wake::reconcile_startup(&state, &host).await.unwrap();
    assert_eq!(recovered, 1);

    let rt = store::get_sess(&host, root_id).await.unwrap().value;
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
    claim_pending_as_orphan(&host, root_id, "orphan_partial").await;
    let post_in = PostInput {
        room_id: room_id.clone(),
        from: Principal::session(root_id),
        surface: Surface::Feed,
        req: PostReq {
            text: "delegating".to_owned(),
            mentions: vec!["@lead".to_owned()],
            reply_to: String::new(),
            end_turn: false,
        },
    };
    ops::post_message(&state, &host, post_in).await.unwrap();
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    let recovered = wake::reconcile_startup(&state, &host).await.unwrap();
    assert_eq!(recovered, 1);

    let rt = store::get_sess(&host, root_id).await.unwrap().value;
    assert!(rt.active_turn.is_none());
    assert_eq!(rt.replies_owed.len(), 1);
    assert_eq!(rt.replies_owed[0].target, Some(Principal::Owner));
    assert_eq!(rt.open_deliveries[0].state, DeliveryState::Read);
    assert!(rt.open_deliveries.iter().any(|d| d.surface == Surface::Engine && d.state == DeliveryState::Pending && d.wake));
    let wakes = host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(wakes.iter().any(|(_, sid)| sid == root_id));
}

#[tokio::test]
async fn render_ui_gates_caller_and_handles_empty_rooms() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let sidebar_req = json!({ "slot": { "kind": "named", "name": "sidebar_top" } });

    for bad in [None, Some("nacho.ui.registry"), Some("dyna.owner"), Some("evil")] {
        let meta = CallMeta {
            caller: bad,
            service: SERVICE,
            method: "render_ui",
        };
        let err = api::dispatch(&state, &host, meta, sidebar_req.clone())
            .await
            .unwrap_err();
        assert_eq!(err.code, "forbidden", "caller {bad:?} must be denied");
    }

    let ok_meta = CallMeta {
        caller: Some("nacho.ui-registry"),
        service: SERVICE,
        method: "render_ui",
    };
    let empty_surface: nacho_contracts::ui::UiSurface = decode(
        api::dispatch(&state, &host, ok_meta, sidebar_req)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(empty_surface.id, "dyna.rooms.sidebar-tree");
    assert!(matches!(
        empty_surface.root,
        nacho_contracts::ui::UiNode::Box { ref children, .. } if children.is_empty()
    ));
}

#[tokio::test]
async fn render_ui_renders_sidebar_tree_header_controls_and_emits_ui_updated() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let room_id = &created.room.id;
    let _child = start_child(&state, &host, room_id, "lead", &created.root_session.id).await;
    let _ = owner_call(&state, &host, "owner_set_paused", json!({ "room_id": room_id, "paused": true }))
        .await
        .unwrap();

    let events = host.events.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let ui_updates = events.iter().filter(|(t, _)| t == nacho_contracts::topics::UI_UPDATED).count();
    assert!(ui_updates >= 3);

    let meta = |slot| {
        (
            CallMeta { caller: Some("nacho.ui-registry"), service: SERVICE, method: "render_ui" },
            json!({ "slot": { "kind": "named", "name": slot } }),
        )
    };
    let (m1, r1) = meta("sidebar_top");
    let sidebar: nacho_contracts::ui::UiSurface =
        decode(api::dispatch(&state, &host, m1, r1).await.unwrap()).unwrap();
    let sidebar_json = serde_json::to_string(&sidebar).unwrap();
    assert!(sidebar_json.contains("ui.select_room"));
    assert!(sidebar_json.contains("ui.select_session"));
    assert!(sidebar_json.contains("lead"));
    assert!(sidebar_json.contains("root"));

    let (m2, r2) = meta("header_extra");
    let header: nacho_contracts::ui::UiSurface =
        decode(api::dispatch(&state, &host, m2, r2).await.unwrap()).unwrap();
    let header_json = serde_json::to_string(&header).unwrap();
    assert!(header_json.contains("Paused"));
    assert!(header_json.contains("Resume"));
    assert!(header_json.contains("rooms.set_paused"));
}
