use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{SERVICE, SERVICE_ROOMS};
use crate::models::{ContextConfig, SystemPromptPayload};

const NACHO_BASE: &str = "You are Nacho, an autonomous coding agent.";

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    room_id: Option<String>,
    room_name: Option<String>,
    sessions: Option<Value>,
}

impl FakeHost {
    fn rooms(sessions: Value) -> Self {
        Self {
            room_id: Some("room_1".to_owned()),
            room_name: Some("dyna".to_owned()),
            sessions: Some(sessions),
            ..Self::default()
        }
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        let missing = || HostError::new("service_not_found", format!("{service}.{method}"));
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (SERVICE_ROOMS, "get_session_room") => Ok(json!({ "room_id": self.room_id })),
            (SERVICE_ROOMS, "list_sessions") => self.sessions.clone().ok_or_else(missing),
            (SERVICE_ROOMS, "get_room") => self
                .room_name
                .as_ref()
                .map(|name| json!({ "id": "room_1", "name": name }))
                .ok_or_else(missing),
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

fn session(id: &str, name: &str, parent: Option<&str>, depth: usize, state: &str) -> Value {
    json!({
        "depth": depth,
        "busy": false,
        "session": { "id": id, "name": name, "parent": parent, "profile": "opus", "state": state }
    })
}

fn tree() -> Value {
    json!({
        "room_id": "room_1",
        "sessions": [
            session("ses_root", "root", None, 0, "idle"),
            session("ses_lead", "build-lead", Some("ses_root"), 1, "working"),
            session("ses_worker", "build-implementer", Some("ses_lead"), 2, "working"),
            session("ses_done", "old-helper", Some("ses_worker"), 3, "closed"),
            session("ses_leaf", "build-reviewer", Some("ses_lead"), 2, "idle"),
        ]
    })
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
fn root_gets_dynas_base_with_its_room_and_no_volatile_sections() {
    let base = base_for(&FakeHost::rooms(tree()), "ses_root");
    assert!(base.starts_with("You are a Dyna agent"));
    assert!(!base.contains("Nacho"));
    assert!(base.contains("# Your role: root"));
    assert!(base.contains("Only the engine writes the first [Dyna] line"));
    assert!(base.contains(
        "Inputs that arrive within a minute of a turn's end are batched into the next turn, except owner posts."
    ));
    assert!(base.contains("Posts without mentions go to the room feed"));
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
    let base = base_for(&FakeHost::rooms(tree()), "ses_lead");
    assert!(base.contains("# Your role: lead"));
    assert!(base.contains("**A result** is the child's final text"));
    assert!(base.contains("**Goals.**"));
    assert!(base.contains("If a direct owner input changes your task, tell your parent."));
    assert!(base.contains(
        "You are build-lead, session ses_lead, in room dyna (ID room_1). Your parent is root."
    ));
}

#[test]
fn a_session_whose_only_child_is_closed_is_still_a_lead() {
    let base = base_for(&FakeHost::rooms(tree()), "ses_worker");
    assert!(base.contains("# Your role: lead"));
    assert!(base.contains("Your parent is build-lead."));
}

#[test]
fn a_session_without_children_gets_the_worker_role() {
    let base = base_for(&FakeHost::rooms(tree()), "ses_leaf");
    assert!(base.contains("# Your role: worker"));
    assert!(!base.contains("# Your role: lead"));
    assert!(base.contains("Your branches are named build-reviewer or start with build-reviewer-."));
}

#[test]
fn the_base_names_only_tools_dynacho_registers() {
    let base = base_for(&FakeHost::rooms(tree()), "ses_root");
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
        "GiB",
        " box",
        " rg",
    ] {
        assert!(!base.contains(gone), "{gone}");
    }
    for tool in [
        "session start",
        "session close",
        "post with end_turn",
        "op grant",
        "Open PRs with pr",
    ] {
        assert!(base.contains(tool), "{tool}");
    }
}

#[test]
fn a_session_at_the_depth_limit_is_told_not_to_start_children() {
    let host = FakeHost::rooms(tree());
    set_max_depth(&host, 2);
    assert!(
        base_for(&host, "ses_leaf")
            .ends_with("This session is at the depth limit (2/2): do not start child sessions.")
    );
    assert!(!base_for(&host, "ses_lead").contains("depth limit"));
}

#[test]
fn the_room_id_stands_in_when_the_room_has_no_name() {
    let host = FakeHost {
        room_name: None,
        ..FakeHost::rooms(tree())
    };
    assert!(base_for(&host, "ses_root").contains("You are root of room room_1 (ID room_1)"));
}

#[test]
fn a_thread_outside_any_room_keeps_nachos_base() {
    assert_eq!(base_for(&FakeHost::default(), "thread_1"), NACHO_BASE);
    let unknown = FakeHost::rooms(tree());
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
