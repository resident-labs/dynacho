#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SESSION_TREE, SessionTreeNode};
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::SERVICE;
use crate::models::{ContextConfig, SystemPromptPayload};

mod project_section;

const NACHO_BASE: &str = "You are Nacho, an autonomous coding agent.";

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    nodes: BTreeMap<String, SessionTreeNode>,
}

impl FakeHost {
    fn with_nodes(nodes: Vec<SessionTreeNode>) -> Self {
        Self {
            kv: Mutex::new(BTreeMap::new()),
            nodes: nodes
                .into_iter()
                .map(|n| (n.session_id.clone(), n))
                .collect(),
        }
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        let missing = || HostError::new("service_not_found", format!("{service}.{method}"));
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (SESSION_TREE, METHOD_GET_NODE) => {
                let req: GetNodeReq = decode(input)?;
                self.nodes
                    .get(&req.session_id)
                    .ok_or_else(|| HostError::new("session_not_found", "missing"))
                    .and_then(encode)
            }
            _ => Err(missing()),
        }
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input)?;
        let value = self
            .kv
            .lock()
            .unwrap()
            .get(&(req.namespace, req.key))
            .cloned();
        encode(&KvGetRes { value })
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let req: KvPutReq = decode(input)?;
        self.kv
            .lock()
            .unwrap()
            .insert((req.namespace, req.key), req.value);
        Ok(json!({ "ok": true }))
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
}

fn node(
    id: &str,
    name: &str,
    scope_name: Option<&str>,
    ancestors: &[&str],
    has_children: bool,
) -> SessionTreeNode {
    SessionTreeNode {
        session_id: id.to_owned(),
        scope_id: "room_1".to_owned(),
        name: Some(name.to_owned()),
        scope_name: scope_name.map(str::to_owned),
        parent_id: ancestors.first().map(|s| (*s).to_owned()),
        ancestors: ancestors.iter().map(|s| (*s).to_owned()).collect(),
        children: Vec::new(),
        has_children,
        ..SessionTreeNode::default()
    }
}

fn tree(scope_name: Option<&str>) -> Vec<SessionTreeNode> {
    vec![
        node("ses_root", "root", scope_name, &[], true),
        node("ses_lead", "build-lead", scope_name, &["ses_root"], true),
        node("ses_worker", "build-implementer", scope_name, &["ses_lead", "ses_root"], true),
        node("ses_leaf", "build-reviewer", scope_name, &["ses_lead", "ses_root"], false),
    ]
}

fn base_for(host: &FakeHost, session_id: &str) -> String {
    let payload = encode(&SystemPromptPayload {
        session_id: session_id.to_owned(),
        base: NACHO_BASE.to_owned(),
        sections: Vec::new(),
    })
    .unwrap();
    let out: SystemPromptPayload =
        decode(block_on(api::on_system_prompt(host, payload)).unwrap()).unwrap();
    assert!(out.sections.is_empty());
    out.base
}

fn set_max_depth(host: &FakeHost, max_depth: usize) {
    let config = ContextConfig {
        owner_utc_offset_minutes: 0,
        max_depth,
    };
    block_on(api::dispatch(
        host,
        SERVICE,
        "set_config",
        encode(&config).unwrap(),
    ))
    .unwrap();
}

#[test]
fn the_base_states_writing_and_compaction_guidance() {
    let base = base_for(&FakeHost::with_nodes(tree(Some("dyna"))), "ses_root");
    assert!(base.contains("reread originals before quoting"));
    assert!(base.contains("Lead with the outcome and failures"));
}

#[test]
fn root_gets_dynas_base_with_its_room_and_no_volatile_sections() {
    let base = base_for(&FakeHost::with_nodes(tree(Some("dyna"))), "ses_root");
    assert!(base.starts_with("You are a Dyna agent"));
    assert!(!base.contains("Nacho"));
    assert!(base.contains("# Your role: root"));
    assert!(base.contains("Only the engine writes the first [Dyna] line"));
    assert!(base.contains(
        "Inputs that arrive within a minute of a turn's end are batched into the next turn, except owner posts."
    ));
    assert!(base.contains("Posts without mentions go to the room feed"));
    assert!(base.contains("a waiting notice can stand in for it, and an explicit post with end_turn takes precedence"));
    assert!(base.contains("except for an input a system notice says has no automatic reply"));
    assert!(!base.contains("**A result**"));
    assert!(!base.contains("**Goals.**"));
    assert!(base.ends_with(
        "# This session\n\nYou are root of room dyna (ID room_1), session ses_root.\nYour branches are named root or start with root-."
    ));
    for volatile in [
        "dyna_children",
        "dyna_holds",
        "dyna_usage",
        "dyna_time",
        "UTC",
    ] {
        assert!(!base.contains(volatile), "{volatile}");
    }
}

#[test]
fn a_session_with_children_gets_the_lead_role() {
    let base = base_for(&FakeHost::with_nodes(tree(Some("dyna"))), "ses_lead");
    assert!(base.contains("# Your role: lead"));
    assert!(base.contains("**A result** is the child's final text"));
    assert!(base.contains("**Goals.**"));
    assert!(base.contains("session close"));
    assert!(base.contains("If a direct owner input changes your task, tell your parent."));
    assert!(base.contains(
        "You are build-lead, session ses_lead, in room dyna (ID room_1). Your parent is root."
    ));
}

#[test]
fn a_session_whose_only_child_is_closed_is_still_a_lead() {
    let base = base_for(&FakeHost::with_nodes(tree(Some("dyna"))), "ses_worker");
    assert!(base.contains("# Your role: lead"));
    assert!(base.contains("Your parent is build-lead."));
}

#[test]
fn a_session_without_children_gets_the_worker_role() {
    let base = base_for(&FakeHost::with_nodes(tree(Some("dyna"))), "ses_leaf");
    assert!(base.contains("# Your role: worker"));
    assert!(!base.contains("# Your role: lead"));
    assert!(base.contains("Your branches are named build-reviewer or start with build-reviewer-."));
}

#[test]
fn the_base_names_only_tools_dynacho_registers() {
    let base = base_for(&FakeHost::with_nodes(tree(Some("dyna"))), "ses_root");
    for gone in [
        "advisor",
        "workflow",
        "codemode",
        "question ask",
        "goal done",
        "goal set",
        "endTurn",
        "skill",
        "/box/cache",
        "/box/shared",
        "GiB",
        " box",
        " rg",
    ] {
        assert!(!base.contains(gone), "{gone}");
    }
    for tool in [
        "session start",
        "post with end_turn",
        "op grant",
        "github_create_pr",
    ] {
        assert!(base.contains(tool), "{tool}");
    }
}

#[test]
fn a_session_at_the_depth_limit_is_told_not_to_start_children() {
    let host = FakeHost::with_nodes(tree(Some("dyna")));
    set_max_depth(&host, 2);
    assert!(
        base_for(&host, "ses_leaf")
            .ends_with("This session is at the depth limit (2/2): do not start child sessions. Session start does not enforce this.")
    );
    assert!(!base_for(&host, "ses_lead").contains("depth limit"));
}

#[test]
fn the_room_id_stands_in_when_the_room_has_no_name() {
    let host = FakeHost::with_nodes(tree(None));
    assert!(base_for(&host, "ses_root").contains("You are root of room room_1 (ID room_1)"));
}

#[test]
fn a_thread_outside_any_room_keeps_nachos_base() {
    assert_eq!(base_for(&FakeHost::default(), "thread_1"), NACHO_BASE);
    let unknown = FakeHost::with_nodes(tree(Some("dyna")));
    assert_eq!(base_for(&unknown, "ses_elsewhere"), NACHO_BASE);
}

#[test]
fn owner_clock_reports_the_configured_offset() {
    let host = FakeHost::default();
    let config = ContextConfig {
        owner_utc_offset_minutes: -300,
        max_depth: 0,
    };
    block_on(api::dispatch(&host, SERVICE, "set_config", encode(&config).unwrap())).unwrap();
    let clock = block_on(api::dispatch(&host, SERVICE, "owner_clock", Value::Null)).unwrap();
    assert_eq!(clock, json!({ "owner_utc_offset_minutes": -300 }));
}
