use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use dyna_room::types::{BoxState, DeliveryState, Principal, SessionState};
use nacho_contracts::agent::{LoopPhase, PreModelMessage, PreModelPayload, RunTurnReq, TurnRes};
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
use crate::manifest::{SERVICE, TOPIC_APPROVAL_CHECK};
use crate::models::{ActiveTurn, BridgePreModelRes, RoomsConfig};
use crate::ops::{CreateRoomRes, ListSessionsRes, MoveSessionRes, PostRes, StartSessionRes};
use crate::store;
use crate::wake;

type InterceptorFn = Box<dyn Fn(&str, Value) -> Option<Value> + Send + Sync>;

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    logs: Mutex<BTreeMap<String, Vec<LogEntry>>>,
    resp_holds: Mutex<BTreeMap<String, Vec<Value>>>,
    turn_results: Mutex<VecDeque<Result<TurnRes, HostError>>>,
    turn_reqs: Mutex<Vec<RunTurnReq>>,
    wakes: Mutex<Vec<(String, String)>>,
    interceptor: Option<InterceptorFn>,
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

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Option<Value>, HostError>> {
        let res = match &self.interceptor {
            Some(hook) => hook(topic, data),
            None => Some(data),
        };
        Box::pin(async move { Ok(res) })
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
        caller: Some("nacho.tools-core"),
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
        PreModelPayload {
            session_id: worker.session.id.clone(),
            turn_id: 1,
            step: 1,
            append: Vec::new(),
        },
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
        PreModelPayload {
            session_id: worker.session.id.clone(),
            turn_id: 1,
            step: 2,
            append: Vec::new(),
        },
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
        interceptor: Some(Box::new(|topic, _| {
            (topic == TOPIC_APPROVAL_CHECK).then_some(json!({"pending_op_id": "op_9"}))
        })),
        ..FakeHost::default()
    };
    let pending = api::check_approval(&pending_host, "session.close", room_id, &actor, json!({}))
        .await
        .unwrap_err();
    assert_eq!(pending.code, "approval_pending");

    let approved_host = FakeHost {
        interceptor: Some(Box::new(|topic, mut data| {
            if topic == TOPIC_APPROVAL_CHECK {
                data["approved"] = json!(true);
            }
            Some(data)
        })),
        ..FakeHost::default()
    };
    api::check_approval(&approved_host, "session.close", room_id, &actor, json!({}))
        .await
        .unwrap();
}

#[tokio::test]
async fn startup_reconciliation_settles_orphaned_working_turn_and_rewakes_pending() {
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

    let settled = wake::reconcile_startup(&state, &host).await.unwrap();
    assert_eq!(settled, 1);
    assert!(store::get_sess(&host, &worker.session.id).await.unwrap().value.active_turn.is_none());
    let wakes = host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clone();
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
    };

    let first = wake::on_pre_model_bridge(
        &state,
        &host,
        PreModelPayload {
            session_id: worker.session.id.clone(),
            turn_id: 1,
            step: 1,
            append: vec![prior.clone()],
        },
    )
    .await
    .unwrap();
    assert_eq!(first.append.len(), 1);
    assert!(!first.append[0].content.contains("from earlier interceptor"));

    let unchanged = wake::on_pre_model_bridge(
        &state,
        &host,
        PreModelPayload {
            session_id: worker.session.id.clone(),
            turn_id: 1,
            step: 2,
            append: vec![prior.clone()],
        },
    )
    .await
    .unwrap();
    assert!(unchanged.append.is_empty());

    let unknown = wake::on_pre_model_bridge(
        &state,
        &host,
        PreModelPayload {
            session_id: "ses_unknown".to_owned(),
            turn_id: 1,
            step: 1,
            append: vec![prior],
        },
    )
    .await
    .unwrap();
    assert!(unknown.append.is_empty());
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
    for allowed in [Some("dyna.checkins"), Some("dyna.github")] {
        let res: PostRes = decode(
            link_call(&state, &host, allowed, "post_notice", payload.clone())
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(res.seq >= 1);
    }
}
