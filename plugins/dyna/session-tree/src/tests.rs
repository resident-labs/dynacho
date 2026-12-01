use dyna_session_contracts::{
    ListNodesRes, METHOD_GET_NODE, METHOD_LIST_NODES, SessionTreeNode,
};
use nacho_contracts::services;
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, block_on, decode};
use crate::manifest::{DEFAULT_SCOPE, SERVICE};

struct FakeHost {
    sessions: Value,
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        _input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let res = match (service, method) {
            (services::SESSION, "list_sessions") => Ok(json!({ "sessions": self.sessions })),
            _ => Err(HostError::new(
                "unknown",
                format!("unexpected call {service}.{method}"),
            )),
        };
        Box::pin(async move { res })
    }
}

fn sample_host() -> FakeHost {
    FakeHost {
        sessions: json!([
            { "id": "s_root", "title": "Root", "kind": "thread" },
            { "id": "s_lead", "title": "Lead", "parent_session_id": "s_root", "kind": "subagent" },
            { "id": "s_worker", "title": "Worker", "parent_session_id": "s_lead", "kind": "subagent" }
        ]),
    }
}

#[test]
fn get_node_builds_lineage_and_errors_on_missing() {
    let host = sample_host();
    let worker: SessionTreeNode = decode(
        block_on(api::dispatch(&host, SERVICE, METHOD_GET_NODE, json!({ "session_id": "s_worker" })))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(worker.scope_id, DEFAULT_SCOPE);
    assert_eq!(worker.parent_id.as_deref(), Some("s_lead"));
    assert_eq!(worker.ancestors, vec!["s_lead", "s_root"]);
    assert!(worker.children.is_empty());

    let root: SessionTreeNode = decode(
        block_on(api::dispatch(&host, SERVICE, METHOD_GET_NODE, json!({ "session_id": "s_root" })))
            .unwrap(),
    )
    .unwrap();
    assert!(root.parent_id.is_none() && root.ancestors.is_empty());
    assert_eq!(root.children, vec!["s_lead"]);

    let missing =
        block_on(api::dispatch(&host, SERVICE, METHOD_GET_NODE, json!({ "session_id": "missing" })))
            .unwrap_err();
    assert_eq!(missing.code, "session_not_found");
    assert!(missing.message.contains("missing"));
}

#[test]
fn list_nodes_filters_scopes() {
    let host = sample_host();
    let all: ListNodesRes =
        decode(block_on(api::dispatch(&host, SERVICE, METHOD_LIST_NODES, json!({}))).unwrap())
            .unwrap();
    assert_eq!(all.nodes.len(), 3);

    let other_scope: ListNodesRes = decode(
        block_on(api::dispatch(&host, SERVICE, METHOD_LIST_NODES, json!({ "scope_id": "other" })))
            .unwrap(),
    )
    .unwrap();
    assert!(other_scope.nodes.is_empty());
}

#[test]
fn get_node_guards_against_parent_cycles() {
    let host = FakeHost {
        sessions: json!([
            { "id": "a", "title": "A", "parent_session_id": "b", "kind": "subagent" },
            { "id": "b", "title": "B", "parent_session_id": "a", "kind": "subagent" }
        ]),
    };
    let node: SessionTreeNode = decode(
        block_on(api::dispatch(&host, SERVICE, METHOD_GET_NODE, json!({ "session_id": "a" })))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(node.ancestors, vec!["b"]);
}

#[test]
fn forks_are_treated_as_roots_not_children() {
    let host = FakeHost {
        sessions: json!([
            { "id": "s_root", "title": "Root", "kind": "thread" },
            { "id": "s_child", "title": "Child", "parent_session_id": "s_root", "kind": "subagent" },
            { "id": "s_fork", "title": "Fork", "parent_session_id": "s_root", "forked_from_seq": 3, "kind": "fork" }
        ]),
    };
    let fork: SessionTreeNode = decode(
        block_on(api::dispatch(&host, SERVICE, METHOD_GET_NODE, json!({ "session_id": "s_fork" })))
            .unwrap(),
    )
    .unwrap();
    assert!(fork.parent_id.is_none());
    assert!(fork.ancestors.is_empty());

    let root: SessionTreeNode = decode(
        block_on(api::dispatch(&host, SERVICE, METHOD_GET_NODE, json!({ "session_id": "s_root" })))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(root.children, vec!["s_child"]);
}
