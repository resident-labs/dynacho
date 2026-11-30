use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

use dyna_room::types::Principal;
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvBatchOp, KvBatchReq, KvBatchRes, KvConflict, KvGetReq, KvGetRes,
};
use serde_json::{Value, json};

use crate::api::{self, CallMeta};
use crate::host::{Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{RESP_SERVICE, ROOMS_SERVICE, SERVICE, TOPIC_SESSION_CLOSED};
use crate::models::{
    OpBucket, OpDecideRes, OpExpireRes, OpGetRes, OpListRes, OpState, OpSubmitRes, OpWithdrawRes,
    QuestionAnswerRes, QuestionAskRes, QuestionListRes, QuestionState,
};
use crate::store::{NS_OP_INDEX, NS_ROOM_OPS, op_index_key, op_rooms_key};

type ExecFn = Box<dyn Fn(&str, Value) -> Result<Value, HostError> + Send + Sync>;

struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    now: AtomicI64,
    sessions: Mutex<Vec<Value>>,
    holds: Mutex<Vec<Value>>,
    notices: Mutex<Vec<Value>>,
    events: Mutex<Vec<(String, Value)>>,
    executor: Mutex<Option<ExecFn>>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            kv: Mutex::new(BTreeMap::new()),
            now: AtomicI64::new(1_000_000),
            sessions: Mutex::new(default_tree_sessions()),
            holds: Mutex::new(Vec::new()),
            notices: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
            executor: Mutex::new(None),
        }
    }
}

fn default_tree_sessions() -> Vec<Value> {
    vec![
        json!({"session": {"id": "root", "parent": null, "state": "open"}}),
        json!({"session": {"id": "lead", "parent": "root", "state": "open"}}),
        json!({"session": {"id": "worker", "parent": "lead", "state": "open"}}),
        json!({"session": {"id": "sibling", "parent": "lead", "state": "open"}}),
    ]
}

impl FakeHost {
    fn set_now(&self, ms: i64) {
        self.now.store(ms, Ordering::SeqCst);
    }

    fn set_executor(&self, f: ExecFn) {
        *self.executor.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_batch") => self.kv_batch(input),
            (ROOMS_SERVICE, "list_sessions") => {
                let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).clone();
                Ok(json!({ "sessions": sessions }))
            }
            (ROOMS_SERVICE, "post_notice") => {
                self.notices.lock().unwrap_or_else(|e| e.into_inner()).push(input);
                Ok(json!({}))
            }
            (RESP_SERVICE, "hold") => {
                self.holds.lock().unwrap_or_else(|e| e.into_inner()).push(input);
                Ok(json!({}))
            }
            (RESP_SERVICE, "release") => {
                let id = input["id"].as_str().unwrap_or_default().to_owned();
                self.holds
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|h| h["id"].as_str() != Some(id.as_str()));
                Ok(json!({}))
            }
            (svc, "execute_approved") => {
                let guard = self.executor.lock().unwrap_or_else(|e| e.into_inner());
                match guard.as_ref() {
                    Some(f) => f(svc, input),
                    None => Ok(json!({"executed_by": svc})),
                }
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
        self.now.load(Ordering::SeqCst)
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

fn call(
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
    block_on(api::dispatch(host, meta, input))
}

#[test]
fn owner_runs_every_class_and_auto_class_runs_immediately() {
    let host = FakeHost::default();
    let owner_op: OpSubmitRes = decode(
        call(
            &host,
            Some("dyna.owner"),
            "op_submit",
            json!({
                "kind": "session.start",
                "room_id": "r1",
                "actor": {"kind": "owner"},
                "class": "owner",
                "args": {"name": "a"},
                "execute_service": "service.dyna_rooms"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(owner_op.operation.state, OpState::Done);
    assert_eq!(owner_op.operation.requested_by, "dyna.owner");

    let auto_op: OpSubmitRes = decode(
        call(
            &host,
            Some("dyna.rooms"),
            "op_submit",
            json!({
                "kind": "session.note",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "worker"},
                "class": "auto",
                "args": {"x": 1},
                "execute_service": "service.dyna_rooms"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(auto_op.operation.state, OpState::Done);
    assert_eq!(auto_op.operation.requested_by, "dyna.rooms");
}

#[test]
fn only_owner_decides_session_request_and_delegated_decider_rules() {
    let host = FakeHost::default();
    let owner_req: OpSubmitRes = decode(
        call(&host, Some("dyna.rooms"), "op_submit", json!({
            "kind": "session.start", "room_id": "r1",
            "actor": {"kind": "session", "session": "worker"},
            "class": "owner", "execute_service": "service.dyna_rooms"
        }))
        .unwrap(),
    )
    .unwrap();
    let id = &owner_req.operation.id;
    assert_eq!(call(&host, Some("dyna.rooms"), "op_decide", json!({"id": id, "approve": true, "actor_session": "lead"})).unwrap_err().code, "forbidden");
    assert_eq!(call(&host, Some("dyna.rooms"), "op_decide", json!({"id": id, "approve": true, "actor_session": "sibling"})).unwrap_err().code, "forbidden");

    let delegated: OpSubmitRes = decode(
        call(&host, Some("dyna.rooms"), "op_submit", json!({
            "kind": "session.start", "room_id": "r1",
            "actor": {"kind": "session", "session": "worker"},
            "args": {"name": "delegated-child"},
            "class": "delegated", "root_approves": true, "execute_service": "service.dyna_rooms"
        }))
        .unwrap(),
    )
    .unwrap();
    let did = &delegated.operation.id;
    assert_eq!(call(&host, Some("dyna.rooms"), "op_decide", json!({"id": did, "approve": true, "actor_session": "worker"})).unwrap_err().code, "forbidden");
    let decided: OpDecideRes = decode(
        call(&host, Some("dyna.rooms"), "op_decide", json!({"id": did, "approve": true, "actor_session": "lead"})).unwrap(),
    )
    .unwrap();
    assert_eq!(decided.operation.state, OpState::Done);
}

#[test]
fn owner_class_waits_pending_until_decided() {
    let host = FakeHost::default();
    let sub: OpSubmitRes = decode(
        call(
            &host,
            Some("dyna.rooms"),
            "op_submit",
            json!({
                "kind": "session.close",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "lead"},
                "execute_service": "service.dyna_rooms"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(sub.operation.state, OpState::Pending);
    let list: OpListRes = decode(
        call(&host, Some("dyna.owner"), "op_list", json!({"room_id": "r1"})).unwrap(),
    )
    .unwrap();
    assert_eq!(list.operations.len(), 1);
    assert_eq!(list.operations[0].decider, Some(Principal::Owner));

    let denied: OpDecideRes = decode(
        call(
            &host,
            Some("dyna.owner"),
            "op_decide",
            json!({"id": &sub.operation.id, "approve": false, "reason": "not now"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(denied.operation.state, OpState::Denied);
    assert_eq!(host.notices.lock().unwrap().len(), 1);
}

#[test]
fn stale_check_prevents_execution_and_marks_failed() {
    let host = FakeHost::default();
    host.set_executor(Box::new(|_, _| {
        Err(HostError::new("tree_error", "target already closed"))
    }));
    let sub: OpSubmitRes = decode(
        call(
            &host,
            Some("dyna.rooms"),
            "op_submit",
            json!({
                "kind": "session.close",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "lead"},
                "execute_service": "service.dyna_rooms"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    let res: OpDecideRes = decode(
        call(
            &host,
            Some("dyna.owner"),
            "op_decide",
            json!({"id": &sub.operation.id, "approve": true}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res.operation.state, OpState::Failed);
    let op_res = res.operation.result.unwrap();
    assert!(!op_res.ok && op_res.cause == "tree_error");
}

#[test]
fn expiry_and_pending_dedup() {
    let host = FakeHost::default();
    let body = json!({
        "kind": "session.start", "room_id": "r1",
        "actor": {"kind": "session", "session": "lead"},
        "args": {"b": 2, "a": 1}, "expires_in_ms": 500
    });
    let first: OpSubmitRes = decode(call(&host, Some("dyna.rooms"), "op_submit", body).unwrap()).unwrap();
    let dup: OpSubmitRes = decode(
        call(&host, Some("dyna.rooms"), "op_submit", json!({
            "kind": "session.start", "room_id": "r1",
            "actor": {"kind": "session", "session": "lead"},
            "args": {"a": 1, "b": 2}, "expires_in_ms": 500
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(dup.deduplicated && dup.operation.id == first.operation.id);

    host.set_now(1_000_600);
    assert_eq!(call(&host, Some("dyna.owner"), "op_decide", json!({"id": &first.operation.id, "approve": true})).unwrap_err().code, "conflict");
    let got: OpGetRes = decode(call(&host, Some("dyna.owner"), "op_get", json!({"id": &first.operation.id})).unwrap()).unwrap();
    assert_eq!(got.operation.state, OpState::Expired);

    let fresh: OpSubmitRes = decode(
        call(&host, Some("dyna.rooms"), "op_submit", json!({
            "kind": "session.start", "room_id": "r1",
            "actor": {"kind": "session", "session": "lead"},
            "args": {"a": 1, "b": 2}, "expires_in_ms": 500
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(!fresh.deduplicated && fresh.operation.id != first.operation.id);
    host.set_now(1_002_000);
    let exp: OpExpireRes = decode(call(&host, Some("dyna.owner"), "op_expire", json!({})).unwrap()).unwrap();
    assert_eq!(exp.expired, vec![fresh.operation.id]);
}

#[test]
fn withdraw_authorization_and_non_pending_conflict() {
    let host = FakeHost::default();
    let sub: OpSubmitRes = decode(
        call(
            &host,
            Some("dyna.rooms"),
            "op_submit",
            json!({
                "kind": "session.start",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "worker"}
            }),
        )
        .unwrap(),
    )
    .unwrap();
    let id = &sub.operation.id;
    assert_eq!(
        call(&host, Some("dyna.rooms"), "op_withdraw", json!({"id": id, "actor_session": "sibling"}))
            .unwrap_err()
            .code,
        "forbidden"
    );
    let w: OpWithdrawRes = decode(
        call(&host, Some("dyna.rooms"), "op_withdraw", json!({"id": id, "actor_session": "worker"}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(w.operation.state, OpState::Withdrawn);
    assert_eq!(
        call(&host, Some("dyna.owner"), "op_withdraw", json!({"id": id}))
            .unwrap_err()
            .code,
        "conflict"
    );
}

#[test]
fn client_id_replay_idempotency_and_caller_scoping() {
    let host = FakeHost::default();
    let first: OpSubmitRes = decode(
        call(
            &host,
            Some("dyna.rooms"),
            "op_submit",
            json!({
                "kind": "session.start",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "worker"},
                "args": {"name": "a"},
                "client_id": "cid-1"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    let replay: OpSubmitRes = decode(
        call(
            &host,
            Some("dyna.rooms"),
            "op_submit",
            json!({
                "kind": "session.start",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "worker"},
                "args": {"name": "different"},
                "client_id": "cid-1"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(replay.deduplicated && replay.operation.id == first.operation.id);

    let other_caller: OpSubmitRes = decode(
        call(
            &host,
            Some("dyna.rooms"),
            "op_submit",
            json!({
                "kind": "session.start",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "lead"},
                "args": {"name": "b"},
                "client_id": "cid-1"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(!other_caller.deduplicated && other_caller.operation.id != first.operation.id);
}

#[test]
fn global_owner_op_isolation() {
    let host = FakeHost::default();
    let global: OpSubmitRes = decode(
        call(
            &host,
            Some("dyna.owner"),
            "op_submit",
            json!({
                "kind": "host.drain",
                "room_id": "",
                "actor": {"kind": "owner"},
                "args": {"host": "arch"}
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(global.operation.room_id.is_empty());
    assert_eq!(
        call(&host, Some("dyna.rooms"), "op_list", json!({"room_id": "", "actor_session": "lead"}))
            .unwrap_err()
            .code,
        "forbidden"
    );
    assert_eq!(
        call(&host, Some("dyna.rooms"), "op_get", json!({"id": &global.operation.id, "actor_session": "lead"}))
            .unwrap_err()
            .code,
        "forbidden"
    );
    let owner_list: OpListRes = decode(
        call(&host, Some("dyna.owner"), "op_list", json!({"room_id": "", "all": true})).unwrap(),
    )
    .unwrap();
    assert_eq!(owner_list.operations.len(), 1);
}

#[test]
fn recover_interrupted_running_and_approved_ops() {
    let host = FakeHost::default();
    let mut sub: OpSubmitRes = decode(
        call(
            &host,
            Some("dyna.rooms"),
            "op_submit",
            json!({
                "kind": "session.start",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "lead"}
            }),
        )
        .unwrap(),
    )
    .unwrap();
    sub.operation.state = OpState::Running;
    let bucket = OpBucket {
        next_num: 1,
        ops: vec![sub.operation.clone()],
    };
    host.kv.lock().unwrap().insert(
        (NS_ROOM_OPS.to_owned(), "room:r1".to_owned()),
        (encode(&bucket).unwrap(), 5),
    );
    host.kv.lock().unwrap().insert(
        (NS_OP_INDEX.to_owned(), op_index_key(&sub.operation.id)),
        (json!({"room_id": "r1"}), 1),
    );
    host.kv.lock().unwrap().insert(
        (NS_OP_INDEX.to_owned(), op_rooms_key()),
        (json!({"rooms": ["r1"]}), 1),
    );

    let recovered = block_on(api::recover_interrupted(&host)).unwrap();
    assert_eq!(recovered, vec![sub.operation.id.clone()]);
    let got: OpGetRes = decode(
        call(&host, Some("dyna.owner"), "op_get", json!({"id": &sub.operation.id})).unwrap(),
    )
    .unwrap();
    assert_eq!(got.operation.state, OpState::Failed);
    assert_eq!(got.operation.result.unwrap().cause, "interrupted");
}

#[test]
fn question_ask_requires_grant_and_validates_limits() {
    let host = FakeHost::default();
    assert_eq!(
        call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "worker", "text": "q?", "meanwhile": "working"}))
            .unwrap_err()
            .code,
        "no_grant"
    );
    let root_q: QuestionAskRes = decode(
        call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "root", "text": "ship?", "meanwhile": "testing", "client_id": "q-cid"}))
            .unwrap(),
    )
    .unwrap();
    let replay_q: QuestionAskRes = decode(
        call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "root", "text": "other?", "meanwhile": "other", "client_id": "q-cid"}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(replay_q.question.id, root_q.question.id);

    let _ = call(&host, Some("dyna.owner"), "grant_ask_owner", json!({"room_id": "r1", "session_id": "worker"})).unwrap();
    assert_eq!(
        call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "worker", "text": "ok?", "meanwhile": "   "}))
            .unwrap_err()
            .code,
        "invalid_input"
    );
    let too_long = "é".repeat(4001);
    assert_eq!(
        call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "worker", "text": too_long, "meanwhile": "wait"}))
            .unwrap_err()
            .code,
        "invalid_input"
    );
    assert_eq!(
        call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "text": "owner q?", "meanwhile": "wait"}))
            .unwrap_err()
            .code,
        "forbidden"
    );
    let worker_q: QuestionAskRes = decode(
        call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "worker", "text": "ready?", "meanwhile": "cleaning"}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(worker_q.question.state, QuestionState::Pending);
    assert_eq!(
        call(&host, Some("dyna.rooms"), "question_answer", json!({"id": &worker_q.question.id, "text": "yes"}))
            .unwrap_err()
            .code,
        "forbidden"
    );
}

#[test]
fn question_list_ordering_and_withdrawn_filtering() {
    let host = FakeHost::default();
    for i in 0..22_i64 {
        host.set_now(2_000 + i);
        let q: QuestionAskRes = decode(
            call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "root", "text": format!("a{i}"), "meanwhile": "m"}))
                .unwrap(),
        )
        .unwrap();
        let _: QuestionAnswerRes = decode(
            call(&host, Some("dyna.owner"), "question_answer", json!({"id": &q.question.id, "text": "ok"}))
                .unwrap(),
        )
        .unwrap();
    }
    host.set_now(3_000);
    let p1: QuestionAskRes = decode(
        call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "root", "text": "p1", "meanwhile": "m"}))
            .unwrap(),
    )
    .unwrap();
    host.set_now(3_001);
    let p2: QuestionAskRes = decode(
        call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "root", "text": "p2", "meanwhile": "m"}))
            .unwrap(),
    )
    .unwrap();
    let _ = call(&host, Some("dyna.owner"), "grant_ask_owner", json!({"room_id": "r1", "session_id": "worker"})).unwrap();
    let _ = call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "worker", "text": "w", "meanwhile": "m"})).unwrap();
    block_on(api::on_event(&host, TOPIC_SESSION_CLOSED, json!({"room_id": "r1", "closed": ["worker"]})));

    let list: QuestionListRes = decode(
        call(&host, Some("dyna.context"), "question_list", json!({"room_id": "r1"})).unwrap(),
    )
    .unwrap();
    assert_eq!(list.questions.len(), 22);
    assert_eq!((list.questions[0].id.as_str(), list.questions[1].id.as_str()), (p1.question.id.as_str(), p2.question.id.as_str()));
    assert!(list.questions.iter().all(|q| q.state != QuestionState::Withdrawn));
    assert_eq!(list.questions[2].asked_at_ms, 2_021);
    assert_eq!(list.questions[21].asked_at_ms, 2_002);
}

#[test]
fn caller_policy_enforces_exact_ids_and_fails_closed() {
    let host = FakeHost::default();
    assert_eq!(call(&host, None, "op_submit", json!({"kind": "x"})).unwrap_err().code, "forbidden");
    assert_eq!(call(&host, None, "op_list", json!({"room_id": "r1"})).unwrap_err().code, "forbidden");
    assert_eq!(call(&host, None, "question_list", json!({"room_id": "r1"})).unwrap_err().code, "forbidden");
    assert_eq!(call(&host, Some("dyna.unknown"), "op_list", json!({"room_id": "r1"})).unwrap_err().code, "forbidden");
    assert_eq!(call(&host, Some("dyna.rooms"), "op_submit", json!({"kind": "x", "room_id": "r1"})).unwrap_err().code, "forbidden");
    assert_eq!(call(&host, Some("dyna.rooms"), "op_decide", json!({"id": "op_1", "approve": true})).unwrap_err().code, "forbidden");
    assert_eq!(call(&host, Some("dyna.owner"), "link_op", json!({"session_id": "s", "room_id": "r1", "payload": {"action": "list"}})).unwrap_err().code, "forbidden");
    assert_eq!(
        call(&host, Some("dyna.link"), "link_question", json!({"session_id": "root", "room_id": "r1", "payload": {"action": "answer", "id": "q1", "text": "no"}}))
            .unwrap_err()
            .code,
        "forbidden"
    );
    let ui_list: OpListRes = decode(call(&host, Some("dyna.ui"), "op_list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert!(ui_list.operations.is_empty());
    let link_list: OpListRes = decode(
        call(&host, Some("dyna.link"), "link_op", json!({"session_id": "worker", "room_id": "r1", "payload": {"action": "list"}}))
            .unwrap(),
    )
    .unwrap();
    assert!(link_list.operations.is_empty());
}

fn render(host: &FakeHost, caller: Option<&str>, slot: &str) -> Result<nacho_contracts::ui::UiSurface, HostError> {
    call(host, caller, "render_ui", json!({ "slot": { "kind": "named", "name": slot } }))
        .and_then(decode)
}

#[test]
fn render_ui_gates_caller_and_rejects_unknown_slot() {
    let host = FakeHost::default();
    for bad in [None, Some("nacho.ui.registry"), Some("dyna.owner"), Some("dyna.ui"), Some("evil")] {
        assert_eq!(render(&host, bad, "status_bar").unwrap_err().code, "forbidden", "caller {bad:?}");
    }
    assert_eq!(
        render(&host, Some("nacho.ui-registry"), "sidebar_top").unwrap_err().code,
        "unknown_slot"
    );
}

#[test]
fn render_ui_is_empty_and_muted_when_nothing_pending() {
    let host = FakeHost::default();
    let pill = render(&host, Some("nacho.ui-registry"), "status_bar").unwrap();
    let json = serde_json::to_string(&pill).unwrap();
    assert!(json.contains("No pending approvals"));
    assert_eq!(pill.id, "dyna.ops.status-pill");
    let banner = render(&host, Some("nacho.ui-registry"), "composer_top").unwrap();
    assert!(matches!(
        banner.root,
        nacho_contracts::ui::UiNode::Box { ref children, .. } if children.is_empty()
    ));
}

#[test]
fn render_ui_lists_pending_ops_and_questions_and_updates_emit() {
    let host = FakeHost::default();
    let op: OpSubmitRes = decode(
        call(&host, Some("dyna.rooms"), "op_submit", json!({
            "kind": "session.start", "room_id": "r1",
            "actor": {"kind": "session", "session": "worker"},
            "summary": "start helper",
            "class": "owner", "execute_service": "service.dyna_rooms"
        }))
        .unwrap(),
    )
    .unwrap();
    let _ = call(&host, Some("dyna.owner"), "grant_ask_owner", json!({"room_id": "r1", "session_id": "worker"})).unwrap();
    let asked: QuestionAskRes = decode(
        call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "worker", "text": "ship it?", "meanwhile": "testing"}))
            .unwrap(),
    )
    .unwrap();

    let pill = render(&host, Some("nacho.ui-registry"), "status_bar").unwrap();
    let pill_json = serde_json::to_string(&pill).unwrap();
    assert!(pill_json.contains("Needs you: 2 pending (1 approval, 1 question)"));

    let banner = render(&host, Some("nacho.ui-registry"), "composer_top").unwrap();
    let banner_json = serde_json::to_string(&banner).unwrap();
    assert!(banner_json.contains("Needs you"));
    assert!(banner_json.contains("start helper"));
    assert!(banner_json.contains("ship it?"));
    assert!(banner_json.contains("ops.decide"));
    assert!(banner_json.contains("ops.question_answer"));
    assert!(banner_json.contains("service.dyna_ui"));
    assert!(banner_json.contains(&op.operation.id));
    assert!(banner_json.contains(&asked.question.id));

    let events = host.events.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let updates = events.iter().filter(|(t, _)| t == nacho_contracts::topics::UI_UPDATED).count();
    assert!(updates >= 2);

    let _ = call(&host, Some("dyna.ui"), "op_decide", json!({"id": op.operation.id, "approve": false})).unwrap();
    let after = render(&host, Some("nacho.ui-registry"), "status_bar").unwrap();
    assert!(serde_json::to_string(&after).unwrap().contains("Needs you: 1 pending (0 approvals, 1 question)"));
}

#[test]
fn composer_banner_shows_session_names_not_ids() {
    let host = FakeHost::default();
    *host.sessions.lock().unwrap_or_else(|e| e.into_inner()) = vec![
        json!({"session": {"id": "worker", "name": "rooms-implementer", "parent": "lead", "state": "open"}}),
    ];
    call(&host, Some("dyna.rooms"), "op_submit", json!({
        "kind": "session.start", "room_id": "r1",
        "actor": {"kind": "session", "session": "worker"},
        "summary": "start helper",
        "class": "owner", "execute_service": "service.dyna_rooms"
    }))
    .unwrap();
    call(&host, Some("dyna.owner"), "grant_ask_owner", json!({"room_id": "r1", "session_id": "worker"})).unwrap();
    call(&host, Some("dyna.rooms"), "question_ask", json!({"room_id": "r1", "actor_session": "worker", "text": "ship it?", "meanwhile": "testing"})).unwrap();
    let banner = render(&host, Some("nacho.ui-registry"), "composer_top").unwrap();
    let banner_json = serde_json::to_string(&banner).unwrap();
    assert_eq!(banner_json.matches("rooms-implementer").count(), 2);
    assert!(!banner_json.contains("\"label\":\"worker\""));
}
