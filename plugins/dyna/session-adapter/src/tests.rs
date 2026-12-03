#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use dyna_session_contracts::{
    DeliverRes, InterruptPendingRes, ListNodesRes, METHOD_DELIVER, METHOD_GET_NODE,
    METHOD_INTERRUPT_PENDING, METHOD_LIST_NODES, SESSION_INBOX, SESSION_TREE, SessionTreeNode,
};
use nacho_contracts::agent::RunTurnReq;
use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvPutReq};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, decode, encode};
use crate::manifest::DEFAULT_SCOPE;

struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    sessions: Mutex<Value>,
    running: Mutex<bool>,
    steer_queued: Mutex<usize>,
    model_ready: Mutex<bool>,
    calls: Mutex<Vec<String>>,
    spawned: Mutex<Vec<RunTurnReq>>,
    appended: Mutex<Vec<Value>>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            kv: Mutex::new(BTreeMap::new()),
            sessions: Mutex::new(json!([])),
            running: Mutex::new(false),
            steer_queued: Mutex::new(1),
            model_ready: Mutex::new(true),
            calls: Mutex::new(Vec::new()),
            spawned: Mutex::new(Vec::new()),
            appended: Mutex::new(Vec::new()),
        }
    }
}

impl FakeHost {
    fn with_sessions(sessions: Value) -> Self {
        let host = Self::default();
        *host.sessions.lock().unwrap() = sessions;
        host
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("{service}.{method}"));
        match (service, method) {
            (services::STORAGE, "kv_get") => {
                let req: KvGetReq = decode(input)?;
                let value = self.kv.lock().unwrap().get(&(req.namespace, req.key)).cloned();
                encode(&KvGetRes { value })
            }
            (services::STORAGE, "kv_put") => {
                let req: KvPutReq = decode(input)?;
                self.kv
                    .lock()
                    .unwrap()
                    .insert((req.namespace, req.key), req.value);
                Ok(Value::Null)
            }
            (services::STORAGE, "kv_delete") => {
                let req: KvDeleteReq = decode(input)?;
                self.kv.lock().unwrap().remove(&(req.namespace, req.key));
                Ok(Value::Null)
            }
            (services::SESSION, "list_sessions") => {
                Ok(json!({ "sessions": self.sessions.lock().unwrap().clone() }))
            }
            (services::SESSION, "append_event") => {
                self.appended.lock().unwrap().push(input);
                Ok(Value::Null)
            }
            (services::RUNTIMES, "turn_status") => Ok(json!({
                "session_id": input["session_id"],
                "running": *self.running.lock().unwrap(),
                "step": 0
            })),
            (services::RUNTIMES, "steer") => Ok(json!({
                "queued": *self.steer_queued.lock().unwrap()
            })),
            (services::PROVIDERS, "resolve_model") => Ok(json!({
                "config": { "provider": "anthropic", "model": "claude-test" },
                "provider_label": "Anthropic",
                "supports_vision": true,
                "context_window": 200000,
                "ready": *self.model_ready.lock().unwrap()
            })),
            _ => Err(HostError::new(
                "unknown",
                format!("unexpected call {service}.{method}"),
            )),
        }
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

    fn spawn_turn(&self, req: RunTurnReq) {
        self.calls.lock().unwrap().push("spawn_turn".to_owned());
        self.spawned.lock().unwrap().push(req);
    }
}

fn sample_tree_host() -> FakeHost {
    FakeHost::with_sessions(json!([
        { "id": "s_root", "title": "Root", "kind": "thread" },
        { "id": "s_lead", "title": "Lead", "parent_session_id": "s_root", "kind": "subagent" },
        { "id": "s_worker", "title": "Worker", "parent_session_id": "s_lead", "kind": "subagent" }
    ]))
}

#[tokio::test]
async fn get_node_builds_lineage_and_errors_on_missing() {
    let host = sample_tree_host();
    let worker: SessionTreeNode = decode(
        api::dispatch(&host, SESSION_TREE, METHOD_GET_NODE, json!({ "session_id": "s_worker" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(worker.scope_id, DEFAULT_SCOPE);
    assert_eq!(worker.name.as_deref(), Some("Worker"));
    assert_eq!(worker.parent_id.as_deref(), Some("s_lead"));
    assert_eq!(worker.ancestors, vec!["s_lead", "s_root"]);
    assert!(worker.children.is_empty() && !worker.has_children);

    let root: SessionTreeNode = decode(
        api::dispatch(&host, SESSION_TREE, METHOD_GET_NODE, json!({ "session_id": "s_root" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(root.parent_id.is_none() && root.ancestors.is_empty());
    assert_eq!(root.name.as_deref(), Some("Root"));
    assert_eq!(root.children, vec!["s_lead"]);
    assert!(root.has_children);

    let missing = api::dispatch(&host, SESSION_TREE, METHOD_GET_NODE, json!({ "session_id": "missing" }))
        .await
        .unwrap_err();
    assert_eq!(missing.code, "session_not_found");
}

#[tokio::test]
async fn list_nodes_filters_scopes_guards_cycles_and_treats_forks_as_roots() {
    let host = sample_tree_host();
    let all: ListNodesRes = decode(
        api::dispatch(&host, SESSION_TREE, METHOD_LIST_NODES, json!({}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(all.nodes.len(), 3);
    let other: ListNodesRes = decode(
        api::dispatch(&host, SESSION_TREE, METHOD_LIST_NODES, json!({ "scope_id": "other" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(other.nodes.is_empty());

    let cyclic = FakeHost::with_sessions(json!([
        { "id": "a", "title": "A", "parent_session_id": "b", "kind": "subagent" },
        { "id": "b", "title": "B", "parent_session_id": "a", "kind": "subagent" }
    ]));
    let node: SessionTreeNode = decode(
        api::dispatch(&cyclic, SESSION_TREE, METHOD_GET_NODE, json!({ "session_id": "a" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(node.ancestors, vec!["b"]);

    let forked = FakeHost::with_sessions(json!([
        { "id": "s_root", "title": "Root", "kind": "thread" },
        { "id": "s_child", "title": "Child", "parent_session_id": "s_root", "kind": "subagent" },
        { "id": "s_fork", "title": "Fork", "parent_session_id": "s_root", "forked_from_seq": 3, "kind": "fork" }
    ]));
    let fork: SessionTreeNode = decode(
        api::dispatch(&forked, SESSION_TREE, METHOD_GET_NODE, json!({ "session_id": "s_fork" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(fork.parent_id.is_none() && fork.ancestors.is_empty());
    let root: SessionTreeNode = decode(
        api::dispatch(&forked, SESSION_TREE, METHOD_GET_NODE, json!({ "session_id": "s_root" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(root.children, vec!["s_child"]);
}

#[tokio::test]
async fn deliver_steers_running_session_and_falls_through_when_queued_zero() {
    let host = FakeHost::default();
    *host.running.lock().unwrap() = true;
    let res: DeliverRes = decode(
        api::dispatch(
            &host,
            SESSION_INBOX,
            METHOD_DELIVER,
            json!({ "session_id": "s1", "text": "job done", "kind": "job", "wake": true }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res, DeliverRes { delivered: true, woke: true });
    assert!(host.spawned.lock().unwrap().is_empty());

    *host.steer_queued.lock().unwrap() = 0;
    let res2: DeliverRes = decode(
        api::dispatch(
            &host,
            SESSION_INBOX,
            METHOD_DELIVER,
            json!({ "session_id": "s1", "text": "raced finish", "kind": "job", "wake": true }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(res2.delivered && res2.woke);
    assert_eq!(host.spawned.lock().unwrap().len(), 1);
    assert_eq!(host.spawned.lock().unwrap()[0].prompt, "raced finish");
    assert_eq!(
        host.spawned.lock().unwrap()[0].max_steps,
        dyna_session_contracts::UNBOUNDED_TURN_MAX_STEPS
    );
}

#[tokio::test]
async fn deliver_persists_dedupe_before_spawn_and_deduplicates() {
    let host = FakeHost::default();
    let req = json!({
        "session_id": "s1",
        "text": "wake me",
        "kind": "job",
        "wake": true,
        "dedupe_key": "j42"
    });
    let first: DeliverRes = decode(
        api::dispatch(&host, SESSION_INBOX, METHOD_DELIVER, req.clone())
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(first.delivered && first.woke);

    let calls = host.calls.lock().unwrap().clone();
    let put_idx = calls.iter().position(|c| c == "service.storage.kv_put").unwrap();
    let spawn_idx = calls.iter().position(|c| c == "spawn_turn").unwrap();
    assert!(put_idx < spawn_idx);

    let second: DeliverRes = decode(
        api::dispatch(&host, SESSION_INBOX, METHOD_DELIVER, req)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(second, DeliverRes { delivered: false, woke: false });
    assert_eq!(host.spawned.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn deliver_clears_dedupe_on_model_not_ready_and_supports_silent_notice() {
    let host = FakeHost::default();
    *host.model_ready.lock().unwrap() = false;
    let err = api::dispatch(
        &host,
        SESSION_INBOX,
        METHOD_DELIVER,
        json!({ "session_id": "s1", "text": "wake", "kind": "job", "wake": true, "dedupe_key": "retry1" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, "model_not_ready");
    assert!(host.kv.lock().unwrap().is_empty());

    let silent: DeliverRes = decode(
        api::dispatch(
            &host,
            SESSION_INBOX,
            METHOD_DELIVER,
            json!({ "session_id": "s1", "text": "fyi", "kind": "note", "wake": false }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(silent, DeliverRes { delivered: true, woke: false });
    assert_eq!(host.appended.lock().unwrap().len(), 1);

    let scope_noop: DeliverRes = decode(
        api::dispatch(
            &host,
            SESSION_INBOX,
            METHOD_DELIVER,
            json!({ "scope_id": DEFAULT_SCOPE, "text": "room feed notice", "kind": "ops", "wake": false }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert_eq!(scope_noop, DeliverRes { delivered: false, woke: false });

    let interrupt: InterruptPendingRes = decode(
        api::dispatch(&host, SESSION_INBOX, METHOD_INTERRUPT_PENDING, json!({ "session_id": "s1" }))
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(!interrupt.pending && interrupt.reason.is_none());
}
