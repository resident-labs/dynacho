use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use dyna_room::types::Principal;
use dyna_session_contracts::{
    DeliverRes, ListNodesRes, METHOD_DELIVER, METHOD_GET_NODE, METHOD_LIST_NODES, SESSION_INBOX,
    SESSION_TREE, SessionTreeNode,
};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde_json::{Value, json};

use crate::api::{self, CallMeta};
use crate::host::{Gate, Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{RESP_SERVICE, SERVICE, TOPIC_SESSION_CLOSED};
use crate::models::{
    OpBucket, OpDecideRes, OpExpireRes, OpGetRes, OpListRes, OpState, OpSubmitRes, OpWithdrawRes,
    Operation, QuestionAnswerRes, QuestionAskRes, QuestionListRes, QuestionState,
};
use crate::store::{NS_OP_INDEX, NS_ROOM_OPS, op_index_key};

type ExecFn = Box<dyn Fn(&str, Value) -> Result<Value, HostError> + Send + Sync>;
type ClassifyFn = Box<dyn Fn(&str, Value) -> Result<Value, HostError> + Send + Sync>;

struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    fail_op_write: AtomicBool,
    now: AtomicI64,
    sessions: Mutex<Vec<Value>>,
    holds: Mutex<Vec<Value>>,
    notices: Mutex<Vec<Value>>,
    activity: Mutex<Vec<Value>>,
    events: Mutex<Vec<(String, Value)>>,
    executor: Mutex<Option<ExecFn>>,
    classifier: Mutex<Option<ClassifyFn>>,
    logs: Mutex<Vec<String>>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            kv: Mutex::new(BTreeMap::new()),
            fail_op_write: AtomicBool::new(false),
            now: AtomicI64::new(1_000_000),
            sessions: Mutex::new(default_tree_sessions()),
            holds: Mutex::new(Vec::new()),
            notices: Mutex::new(Vec::new()),
            activity: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
            executor: Mutex::new(None),
            classifier: Mutex::new(None),
            logs: Mutex::new(Vec::new()),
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

    fn set_classifier(&self, f: ClassifyFn) {
        *self.classifier.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    fn entry_to_node(entry: &Value) -> SessionTreeNode {
        let s = &entry["session"];
        SessionTreeNode {
            session_id: s["id"].as_str().unwrap_or_default().to_owned(),
            scope_id: entry["scope_id"].as_str().unwrap_or("r1").to_owned(),
            name: s["name"]
                .as_str()
                .filter(|n| !n.is_empty())
                .map(str::to_owned),
            parent_id: s["parent"].as_str().map(str::to_owned),
            active: s["state"].as_str().unwrap_or("open") == "open",
            ..SessionTreeNode::default()
        }
    }

    fn list_nodes(&self, input: &Value) -> Result<Value, HostError> {
        let include_inactive = input["include_inactive"].as_bool().unwrap_or(false);
        let nodes: Vec<SessionTreeNode> = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(Self::entry_to_node)
            .filter(|n| {
                input["scope_id"].as_str().is_none_or(|id| n.scope_id == id)
                    && (include_inactive || n.active)
            })
            .collect();
        encode(&ListNodesRes { nodes })
    }

    fn get_node(&self, input: &Value) -> Result<Value, HostError> {
        let id = input["session_id"].as_str().unwrap_or_default();
        let found = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|s| s["session"]["id"].as_str() == Some(id))
            .cloned();
        match found {
            Some(entry) => encode(&Self::entry_to_node(&entry)),
            None => Err(HostError::new("session_not_found", id)),
        }
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_delete") => self.kv_delete(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (SESSION_TREE, METHOD_LIST_NODES) => self.list_nodes(&input),
            (SESSION_INBOX, METHOD_DELIVER) => {
                let wake = input["wake"].as_bool().unwrap_or(false);
                self.notices.lock().unwrap_or_else(|e| e.into_inner()).push(input);
                encode(&DeliverRes {
                    delivered: true,
                    woke: wake,
                })
            }
            (services::SESSION, "append_event") => {
                self.activity.lock().unwrap().push(input);
                Ok(Value::Null)
            }
            (SESSION_TREE, METHOD_GET_NODE) => self.get_node(&input),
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
        let value = guard.get(&(req.namespace, req.key)).cloned();
        encode(&KvGetRes { value })
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let req: KvPutReq = decode(input)?;
        if req.namespace == NS_ROOM_OPS && self.fail_op_write.load(Ordering::SeqCst) {
            return Err(HostError::new("storage_error", "failed to write op bucket"));
        }
        let mut guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert((req.namespace, req.key), req.value);
        Ok(Value::Null)
    }

    fn kv_delete(&self, input: Value) -> Result<Value, HostError> {
        let req: KvDeleteReq = decode(input)?;
        let mut guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(req.namespace, req.key));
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

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let guard = self.classifier.lock().unwrap_or_else(|e| e.into_inner());
        let res = match guard.as_ref() {
            Some(f) => f(topic, data),
            None => Ok(data),
        };
        Box::pin(async move { res })
    }

    fn log(&self, _level: &str, message: &str) {
        self.logs.lock().unwrap_or_else(|e| e.into_inner()).push(message.to_owned());
    }

    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

fn call(
    host: &FakeHost,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    let meta = CallMeta {
        service: SERVICE,
        method,
    };
    block_on(api::dispatch(host, &Gate::default(), meta, input))
}

#[test]
fn owner_runs_every_class_and_auto_class_runs_immediately() {
    let host = FakeHost::default();
    let owner_op: OpSubmitRes = decode(
        call(
            &host,
            "op_submit",
            json!({
                "plugin_id": "dyna.owner",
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
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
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
fn only_the_owner_decides_an_owner_class_request() {
    let host = FakeHost::default();
    let owner_req: OpSubmitRes = decode(
        call(&host, "op_submit", json!({
            "plugin_id": "dyna.rooms",
            "kind": "session.start", "room_id": "r1",
            "actor": {"kind": "session", "session": "worker"},
            "class": "owner", "execute_service": "service.dyna_rooms"
        }))
        .unwrap(),
    )
    .unwrap();
    let id = &owner_req.operation.id;
    assert_eq!(
        call(
            &host,
            "op_decide",
            json!({"id": id, "decision": "allow", "actor_session": "lead"})
        )
        .unwrap_err()
        .code,
        "forbidden"
    );
    assert_eq!(
        call(
            &host,
            "op_decide",
            json!({"id": id, "decision": "allow", "actor_session": "sibling"})
        )
        .unwrap_err()
        .code,
        "forbidden"
    );
}

#[test]
fn delegated_request_is_decided_by_root_not_by_its_requester_or_lead() {
    let host = FakeHost::default();
    let delegated: OpSubmitRes = decode(
        call(
            &host,
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
                "kind": "session.start", "room_id": "r1",
                "actor": {"kind": "session", "session": "worker"},
                "args": {"name": "delegated-child"},
                "class": "delegated", "execute_service": "service.dyna_rooms"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    let did = &delegated.operation.id;
    assert_eq!(
        call(
            &host,
            "op_decide",
            json!({"id": did, "decision": "allow", "actor_session": "worker"})
        )
        .unwrap_err()
        .code,
        "forbidden"
    );
    assert_eq!(
        call(
            &host,
            "op_decide",
            json!({"id": did, "decision": "allow", "actor_session": "lead"})
        )
        .unwrap_err()
        .code,
        "forbidden"
    );
    let decided: OpDecideRes = decode(
        call(
            &host,
            "op_decide",
            json!({"id": did, "decision": "allow", "actor_session": "root"}),
        )
        .unwrap(),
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
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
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
        call(&host, "op_list", json!({"room_id": "r1"})).unwrap(),
    )
    .unwrap();
    assert_eq!(list.operations.len(), 1);
    assert_eq!(list.operations[0].decider, Some(Principal::Owner));

    let denied: OpDecideRes = decode(
        call(
            &host,
            "op_decide",
            json!({"id": &sub.operation.id, "decision": "deny", "reason": "not now"}),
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
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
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
            "op_decide",
            json!({"id": &sub.operation.id, "decision": "allow"}),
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
        "plugin_id": "dyna.rooms",
        "kind": "session.start", "room_id": "r1",
        "actor": {"kind": "session", "session": "lead"},
        "args": {"b": 2, "a": 1}, "expires_in_ms": 500
    });
    let first: OpSubmitRes = decode(call(&host, "op_submit", body).unwrap()).unwrap();
    let dup: OpSubmitRes = decode(
        call(&host, "op_submit", json!({
            "plugin_id": "dyna.rooms",
            "kind": "session.start", "room_id": "r1",
            "actor": {"kind": "session", "session": "lead"},
            "args": {"a": 1, "b": 2}, "expires_in_ms": 500
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(dup.deduplicated && dup.operation.id == first.operation.id);

    host.set_now(1_000_600);
    assert_eq!(
        call(
            &host,
            "op_decide",
            json!({"id": &first.operation.id, "decision": "allow"})
        )
        .unwrap_err()
        .code,
        "conflict"
    );
    let _ = call(&host, "op_expire", json!({})).unwrap();
    let got: OpGetRes = decode(call(&host, "op_get", json!({"id": &first.operation.id})).unwrap()).unwrap();
    assert_eq!(got.operation.state, OpState::Expired);

    let fresh: OpSubmitRes = decode(
        call(&host, "op_submit", json!({
            "plugin_id": "dyna.rooms",
            "kind": "session.start", "room_id": "r1",
            "actor": {"kind": "session", "session": "lead"},
            "args": {"a": 1, "b": 2}, "expires_in_ms": 500
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(!fresh.deduplicated && fresh.operation.id != first.operation.id);
    host.set_now(1_002_000);
    let exp: OpExpireRes = decode(call(&host, "op_expire", json!({})).unwrap()).unwrap();
    assert_eq!(exp.expired, vec![fresh.operation.id]);
}

#[test]
fn withdraw_authorization_and_non_pending_conflict() {
    let host = FakeHost::default();
    let sub: OpSubmitRes = decode(
        call(
            &host,
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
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
        call(&host, "op_withdraw", json!({"id": id, "actor_session": "sibling"}))
            .unwrap_err()
            .code,
        "forbidden"
    );
    let w: OpWithdrawRes = decode(
        call(&host, "op_withdraw", json!({"id": id, "actor_session": "worker"}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(w.operation.state, OpState::Withdrawn);
    assert_eq!(
        call(&host, "op_withdraw", json!({"id": id}))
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
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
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
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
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
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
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
            "op_submit",
            json!({
                "plugin_id": "dyna.owner",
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
        call(&host, "op_list", json!({"room_id": "", "actor_session": "lead"}))
            .unwrap_err()
            .code,
        "forbidden"
    );
    assert_eq!(
        call(&host, "op_get", json!({"id": &global.operation.id, "actor_session": "lead"}))
            .unwrap_err()
            .code,
        "forbidden"
    );
    let owner_list: OpListRes = decode(
        call(&host, "op_list", json!({"room_id": "", "all": true})).unwrap(),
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
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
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
    host.kv
        .lock()
        .unwrap()
        .insert((NS_ROOM_OPS.to_owned(), "room:r1".to_owned()), encode(&bucket).unwrap());

    *host.executor.lock().unwrap() = Some(Box::new(|_, _| panic!("recovery must never replay")));
    let recovered = block_on(api::recover_interrupted(&host, &Gate::default())).unwrap();
    assert_eq!(recovered, vec![sub.operation.id.clone()]);
    let got: OpGetRes = decode(
        call(&host, "op_get", json!({"id": &sub.operation.id})).unwrap(),
    )
    .unwrap();
    assert_eq!(got.operation.state, OpState::Failed);
    let result = got.operation.result.unwrap();
    assert!(!result.ok && result.cause == "unknown_interrupted");
    assert_eq!(
        result.output,
        json!({ "ok": false, "status": "unknown_interrupted", "exit_code": null, "truncated": false })
    );
    let events = host.events.lock().unwrap().clone();
    assert!(events.iter().any(|(topic, payload)| {
        topic == crate::manifest::TOPIC_OP_RAN
            && payload["op_id"] == sub.operation.id
            && payload["state"] == "failed"
            && payload["result"]["cause"] == "unknown_interrupted"
    }));
    let notices = host.notices.lock().unwrap().clone();
    assert!(
        notices.iter().any(|p| {
            p["session_id"] == "lead"
                && p["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("but failed:") && t.contains("remote state unknown"))
        }),
        "expected requester failure notice on recovery: {notices:?}"
    );
}

#[test]
fn late_completion_after_recovery_does_not_overwrite_terminal_op_or_renotify() {
    let host = std::sync::Arc::new(FakeHost::default());
    let sub: OpSubmitRes = decode(
        call(
            host.as_ref(),
            "op_submit",
            json!({
                "plugin_id": "dyna.machine-tools",
                "kind": "machine.exec.mch_1",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "lead"},
                "class": "owner",
                "execute_service": "service.dyna_machine_tools"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    let host_for_exec = std::sync::Arc::clone(&host);
    *host.executor.lock().unwrap() = Some(Box::new(move |_, _| {
        let recovered = block_on(api::recover_interrupted(
            host_for_exec.as_ref(),
            &Gate::default(),
        ))
        .unwrap();
        assert_eq!(recovered.len(), 1);
        Ok(json!({ "ok": true, "status": "done", "exit_code": 0, "truncated": false }))
    }));

    let decided: OpDecideRes = decode(
        call(host.as_ref(), "op_decide", json!({ "id": &sub.operation.id, "decision": "allow" })).unwrap(),
    )
    .unwrap();
    assert_eq!(decided.operation.state, OpState::Failed);
    assert_eq!(decided.operation.result.as_ref().unwrap().cause, "unknown_interrupted");

    let got: OpGetRes = decode(call(host.as_ref(), "op_get", json!({ "id": &sub.operation.id })).unwrap()).unwrap();
    assert_eq!(got.operation.state, OpState::Failed);
    assert_eq!(got.operation.result.unwrap().cause, "unknown_interrupted");

    let ran_count = host
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|(t, _)| t == crate::manifest::TOPIC_OP_RAN)
        .count();
    assert_eq!(ran_count, 1);
    let notice_count = host
        .notices
        .lock()
        .unwrap()
        .iter()
        .filter(|n| n["session_id"] == "lead")
        .count();
    assert_eq!(notice_count, 1);
}

#[test]
fn recovery_before_dispatch_prevents_run_approved_op_from_executing() {
    let host = FakeHost::default();
    let mut sub: OpSubmitRes = decode(
        call(
            &host,
            "op_submit",
            json!({
                "plugin_id": "dyna.machine-tools",
                "kind": "machine.exec.mch_1",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "lead"},
                "class": "owner",
                "execute_service": "service.dyna_machine_tools"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    sub.operation.state = OpState::Approved;
    let bucket = OpBucket {
        next_num: 1,
        ops: vec![sub.operation.clone()],
    };
    host.kv
        .lock()
        .unwrap()
        .insert((NS_ROOM_OPS.to_owned(), "room:r1".to_owned()), encode(&bucket).unwrap());

    *host.executor.lock().unwrap() = Some(Box::new(|_, _| panic!("recovered op must never execute")));
    let recovered = block_on(api::recover_interrupted(&host, &Gate::default())).unwrap();
    assert_eq!(recovered, vec![sub.operation.id.clone()]);

    let (ran, committed) =
        block_on(api::run_approved_op(&host, &Gate::default(), "r1", &sub.operation.id)).unwrap();
    assert!(!committed);
    assert_eq!(ran.state, OpState::Failed);
    assert_eq!(ran.result.unwrap().cause, "unknown_interrupted");

    let got: OpGetRes = decode(call(&host, "op_get", json!({ "id": &sub.operation.id })).unwrap()).unwrap();
    assert_eq!(got.operation.state, OpState::Failed);
    assert_eq!(got.operation.result.unwrap().cause, "unknown_interrupted");
    let ran_count = host
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|(t, _)| t == crate::manifest::TOPIC_OP_RAN)
        .count();
    assert_eq!(ran_count, 1);
    let notice_count = host
        .notices
        .lock()
        .unwrap()
        .iter()
        .filter(|n| n["session_id"] == "lead")
        .count();
    assert_eq!(notice_count, 1);
}

#[test]
fn question_ask_validates_limits_and_replays() {
    let host = FakeHost::default();
    let root_q: QuestionAskRes = decode(
        call(&host, "question_ask", json!({"room_id": "r1", "actor_session": "root", "text": "ship?", "meanwhile": "testing", "client_id": "q-cid"}))
            .unwrap(),
    )
    .unwrap();
    let replay_q: QuestionAskRes = decode(
        call(&host, "question_ask", json!({"room_id": "r1", "actor_session": "root", "text": "other?", "meanwhile": "other", "client_id": "q-cid"}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(replay_q.question.id, root_q.question.id);

    assert_eq!(
        call(&host, "question_ask", json!({"room_id": "r1", "actor_session": "worker", "text": "ok?", "meanwhile": "   "}))
            .unwrap_err()
            .code,
        "invalid_input"
    );
    let too_long = "é".repeat(4001);
    assert_eq!(
        call(&host, "question_ask", json!({"room_id": "r1", "actor_session": "worker", "text": too_long, "meanwhile": "wait"}))
            .unwrap_err()
            .code,
        "invalid_input"
    );
    assert_eq!(
        call(&host, "question_ask", json!({"room_id": "r1", "text": "owner q?", "meanwhile": "wait"}))
            .unwrap_err()
            .code,
        "forbidden"
    );
    let worker_q: QuestionAskRes = decode(
        call(&host, "question_ask", json!({"room_id": "r1", "actor_session": "worker", "text": "ready?", "meanwhile": "cleaning"}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(worker_q.question.state, QuestionState::Pending);
}

#[test]
fn question_list_ordering_and_withdrawn_filtering() {
    let host = FakeHost::default();
    for i in 0..22_i64 {
        host.set_now(2_000 + i);
        let q: QuestionAskRes = decode(
            call(&host, "question_ask", json!({"room_id": "r1", "actor_session": "root", "text": format!("a{i}"), "meanwhile": "m"}))
                .unwrap(),
        )
        .unwrap();
        let _: QuestionAnswerRes = decode(
            call(&host, "question_answer", json!({"id": &q.question.id, "text": "ok"}))
                .unwrap(),
        )
        .unwrap();
    }
    host.set_now(3_000);
    let p1: QuestionAskRes = decode(
        call(&host, "question_ask", json!({"room_id": "r1", "actor_session": "root", "text": "p1", "meanwhile": "m"}))
            .unwrap(),
    )
    .unwrap();
    host.set_now(3_001);
    let p2: QuestionAskRes = decode(
        call(&host, "question_ask", json!({"room_id": "r1", "actor_session": "root", "text": "p2", "meanwhile": "m"}))
            .unwrap(),
    )
    .unwrap();
    let _ = call(&host, "question_ask", json!({"room_id": "r1", "actor_session": "worker", "text": "w", "meanwhile": "m"})).unwrap();
    block_on(api::on_event(&host, &Gate::default(), TOPIC_SESSION_CLOSED, json!({"room_id": "r1", "closed": ["worker"]})));

    let list: QuestionListRes = decode(
        call(&host, "question_list", json!({"room_id": "r1"})).unwrap(),
    )
    .unwrap();
    assert_eq!(list.questions.len(), 22);
    assert_eq!((list.questions[0].id.as_str(), list.questions[1].id.as_str()), (p1.question.id.as_str(), p2.question.id.as_str()));
    assert!(list.questions.iter().all(|q| q.state != QuestionState::Withdrawn));
    assert_eq!(list.questions[2].asked_at_ms, 2_021);
    assert_eq!(list.questions[21].asked_at_ms, 2_002);
}

#[test]
fn link_paths_list_works() {
    let host = FakeHost::default();
    let ui_list: OpListRes = decode(call(&host, "op_list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert!(ui_list.operations.is_empty());
    let link_list: OpListRes = decode(
        call(&host, "link_op", json!({"session_id": "worker", "room_id": "r1", "payload": {"action": "list"}}))
            .unwrap(),
    )
    .unwrap();
    assert!(link_list.operations.is_empty());
}

#[test]
fn reconcile_indexes_rebuilds_a_missing_op_index() {
    let host = FakeHost::default();
    let sub: OpSubmitRes = decode(
        call(
            &host,
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
                "kind": "session.start",
                "room_id": "r1",
                "actor": {"kind": "session", "session": "lead"}
            }),
        )
        .unwrap(),
    )
    .unwrap();
    let index = (NS_OP_INDEX.to_owned(), op_index_key(&sub.operation.id));
    assert!(host.kv.lock().unwrap().remove(&index).is_some());
    let missing = call(&host, "op_get", json!({"id": &sub.operation.id}));
    assert_eq!(missing.unwrap_err().code, "not_found");

    block_on(api::reconcile_indexes(&host)).unwrap();

    let got: OpGetRes = decode(
        call(&host, "op_get", json!({"id": &sub.operation.id})).unwrap(),
    )
    .unwrap();
    assert_eq!(got.operation.id, sub.operation.id);
}

#[test]
fn global_and_room_named_global_get_distinct_op_ids() {
    let host = FakeHost::default();
    let global: OpSubmitRes = decode(
        call(
            &host,
            "op_submit",
            json!({"plugin_id": "dyna.owner", "kind": "host.drain", "room_id": "", "actor": {"kind": "owner"}}),
        )
        .unwrap(),
    )
    .unwrap();
    let room: OpSubmitRes = decode(
        call(
            &host,
            "op_submit",
            json!({"plugin_id": "dyna.owner", "kind": "host.drain", "room_id": "global", "actor": {"kind": "owner"}}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_ne!(global.operation.id, room.operation.id);
}

#[test]
fn listing_skips_an_undecodable_bucket_and_keeps_room_ids_that_start_with_room() {
    let host = FakeHost::default();
    let sub: OpSubmitRes = decode(
        call(
            &host,
            "op_submit",
            json!({
                "plugin_id": "dyna.rooms",
                "kind": "session.start",
                "room_id": "room:x",
                "actor": {"kind": "session", "session": "lead"}
            }),
        )
        .unwrap(),
    )
    .unwrap();
    host.kv
        .lock()
        .unwrap()
        .insert((NS_ROOM_OPS.to_owned(), "room:bad".to_owned()), json!("garbage"));
    let index = (NS_OP_INDEX.to_owned(), op_index_key(&sub.operation.id));
    host.kv.lock().unwrap().remove(&index);

    block_on(api::reconcile_indexes(&host)).unwrap();

    let got: OpGetRes = decode(
        call(&host, "op_get", json!({"id": &sub.operation.id})).unwrap(),
    )
    .unwrap();
    assert_eq!(got.operation.room_id, "room:x");
    let logs = host.logs.lock().unwrap();
    assert_eq!(logs.len(), 1);
    assert!(logs[0].contains("room:bad"));
}

mod authority;
mod climb;
mod decide_grant;
mod decider;
mod pre_invoke;
mod question_climb;
mod tools;
mod ui;
