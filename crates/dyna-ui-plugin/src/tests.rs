#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Mutex;

use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvConflict, KvGetReq, KvGetRes};
use nacho_contracts::topics;
use nacho_contracts::ui::{UiActionReq, UiActionRes};
use serde_json::{Value, json};

use crate::api::{self, CallMeta};
use crate::host::{Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{ID, OPS_SERVICE, ROOMS_SERVICE, SERVICE, SIDEBAR_SERVICE};
use crate::models::UiSelection;
use crate::store;

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    owner_calls: Mutex<Vec<(String, Value)>>,
    events: Mutex<Vec<(String, Value)>>,
}

impl FakeHost {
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
        for op in req.ops.iter() {
            let KvBatchOp::Put {
                namespace,
                key,
                expected_version: Some(exp),
                ..
            } = op
            else {
                continue;
            };
            let actual = guard
                .get(&(namespace.clone(), key.clone()))
                .map_or(0, |v| v.1);
            if actual != *exp {
                return encode(&KvBatchRes {
                    applied: false,
                    versions: Vec::new(),
                    conflicts: vec![KvConflict {
                        namespace: namespace.clone(),
                        key: key.clone(),
                        expected_version: *exp,
                        actual_version: actual,
                    }],
                });
            }
        }
        let mut versions = Vec::new();
        for op in req.ops {
            if let KvBatchOp::Put {
                namespace,
                key,
                value,
                ..
            } = op
            {
                let next = guard
                    .get(&(namespace.clone(), key.clone()))
                    .map_or(0, |v| v.1)
                    + 1;
                guard.insert((namespace, key), (value, next));
                versions.push(next);
            }
        }
        encode(&KvBatchRes {
            applied: true,
            versions,
            conflicts: Vec::new(),
        })
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_batch") => self.kv_batch(input),
            (ROOMS_SERVICE, "list_rooms") => {
                Ok(json!({ "rooms": [{ "id": "r1" }, { "id": "r2" }] }))
            }
            (ROOMS_SERVICE | OPS_SERVICE | SIDEBAR_SERVICE, m) => {
                self.owner_calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((format!("{service}.{m}"), input.clone()));
                Ok(json!({ "forwarded": m, "echo": input }))
            }
            _ => Err(HostError::new(
                "service_not_found",
                format!("{service}.{method}"),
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

    fn emit<'a>(&'a self, topic: &'a str, data: Value) -> HostFuture<'a, Result<(), HostError>> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((topic.to_owned(), data));
        Box::pin(async { Ok(()) })
    }
}

fn action_req(action_id: &str, payload: Value) -> Value {
    encode(&UiActionReq {
        surface_id: "test".to_owned(),
        plugin_id: ID.to_owned(),
        service: SERVICE.to_owned(),
        action_id: action_id.to_owned(),
        payload,
    })
    .unwrap()
}

#[test]
fn caller_policy_gates_ui_action_and_get_selection() {
    let host = FakeHost::default();
    let req = action_req("ui.select_room", json!({ "room_id": "r1" }));

    for bad_caller in [
        None,
        Some("nacho.ui.registry"),
        Some("dyna.rooms"),
        Some("evil"),
    ] {
        let meta = CallMeta {
            caller: bad_caller,
            service: SERVICE,
            method: "ui_action",
        };
        let err = block_on(api::dispatch(&host, meta, req.clone())).unwrap_err();
        assert_eq!(
            err.code, "forbidden",
            "caller {bad_caller:?} should be denied"
        );
    }

    let ok_meta = CallMeta {
        caller: Some("nacho.ui-registry"),
        service: SERVICE,
        method: "ui_action",
    };
    let res: UiActionRes = decode(block_on(api::dispatch(&host, ok_meta, req)).unwrap()).unwrap();
    assert!(res.ok);

    let denied_sel = CallMeta {
        caller: Some("nacho.ui-registry"),
        service: SERVICE,
        method: "get_selection",
    };
    assert_eq!(
        block_on(api::dispatch(&host, denied_sel, Value::Null))
            .unwrap_err()
            .code,
        "forbidden"
    );

    let allowed_sel = CallMeta {
        caller: Some("dyna.rooms"),
        service: SERVICE,
        method: "get_selection",
    };
    let sel: UiSelection =
        decode(block_on(api::dispatch(&host, allowed_sel, Value::Null)).unwrap()).unwrap();
    assert_eq!(sel.active_room_id.as_deref(), Some("r1"));
}

fn selection(host: &FakeHost, caller: &'static str) -> UiSelection {
    let meta = CallMeta {
        caller: Some(caller),
        service: SERVICE,
        method: "get_selection",
    };
    decode(block_on(api::dispatch(host, meta, Value::Null)).unwrap()).unwrap()
}

#[test]
fn navigation_actions_persist_selection_and_emit_ui_updated() {
    let host = FakeHost::default();
    let ui_meta = CallMeta {
        caller: Some("nacho.ui-registry"),
        service: SERVICE,
        method: "ui_action",
    };

    let _: UiActionRes = decode(
        block_on(api::dispatch(
            &host,
            CallMeta { ..ui_meta },
            action_req(
                "ui.select_session",
                json!({ "room_id": "r1", "session_id": "s1" }),
            ),
        ))
        .unwrap(),
    )
    .unwrap();
    let _: UiActionRes = decode(
        block_on(api::dispatch(
            &host,
            CallMeta { ..ui_meta },
            action_req("ui.set_depth_filter", json!({ "depth": "root" })),
        ))
        .unwrap(),
    )
    .unwrap();

    let sel = selection(&host, "dyna.ops");
    assert_eq!(sel.active_room_id.as_deref(), Some("r1"));
    assert_eq!(sel.active_session_id.as_deref(), Some("s1"));
    assert_eq!(sel.feed_depth_filter, "root");

    let _: UiActionRes = decode(
        block_on(api::dispatch(
            &host,
            CallMeta { ..ui_meta },
            action_req("ui.select_room", json!({ "room_id": "r2" })),
        ))
        .unwrap(),
    )
    .unwrap();
    let sel2 = selection(&host, "dyna.rooms");
    assert_eq!(sel2.active_room_id.as_deref(), Some("r2"));
    assert_eq!(sel2.active_session_id, None);

    let events = host.events.lock().unwrap().clone();
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|(t, _)| t == topics::UI_UPDATED));
}

fn forward_cases() -> [(&'static str, &'static str, Value); 9] {
    [
        (
            "rooms.set_paused",
            "owner_set_paused",
            json!({ "room_id": "r1", "paused": true }),
        ),
        (
            "rooms.create_room",
            "create_room",
            json!({ "name": "demo" }),
        ),
        (
            "rooms.owner_post",
            "owner_post",
            json!({ "room_id": "r1", "text": "hi" }),
        ),
        (
            "rooms.session_start",
            "owner_start_session",
            json!({ "room_id": "r1", "name": "w1" }),
        ),
        (
            "rooms.session_close",
            "owner_close_session",
            json!({ "room_id": "r1", "session_id": "s1" }),
        ),
        (
            "rooms.session_move",
            "owner_move_session",
            json!({ "room_id": "r1", "session_id": "s1", "new_parent": "s0" }),
        ),
        (
            "ops.decide",
            "op_decide",
            json!({ "id": "op1", "approve": true }),
        ),
        ("ops.withdraw", "op_withdraw", json!({ "id": "op1" })),
        (
            "ops.question_answer",
            "question_answer",
            json!({ "id": "q1", "answer_field": "dyna_q_answer_q1", "fields": { "dyna_q_answer_q1": "ship it" } }),
        ),
    ]
}

#[test]
fn actions_forward_to_rooms_and_ops_and_reject_unknown() {
    let host = FakeHost::default();
    let cases = forward_cases();

    for (action_id, expected_method, payload) in cases {
        let meta = CallMeta {
            caller: Some("nacho.ui-registry"),
            service: SERVICE,
            method: "ui_action",
        };
        let res: UiActionRes =
            decode(block_on(api::dispatch(&host, meta, action_req(action_id, payload))).unwrap())
                .unwrap();
        assert!(res.ok, "action {action_id} should succeed");
        assert_eq!(res.data["forwarded"], expected_method);
    }

    let calls = host.owner_calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 9);
    assert_eq!(calls[0].0, "service.dyna_rooms.owner_set_paused");
    assert_eq!(calls[8].0, "service.dyna_ops.question_answer");
    assert_eq!(calls[8].1, json!({ "id": "q1", "text": "ship it" }));

    let unknown_meta = CallMeta {
        caller: Some("nacho.ui-registry"),
        service: SERVICE,
        method: "ui_action",
    };
    let unknown: UiActionRes = decode(
        block_on(api::dispatch(
            &host,
            unknown_meta,
            action_req("nope.unknown", json!({})),
        ))
        .unwrap(),
    )
    .unwrap();
    assert!(!unknown.ok);
    assert!(unknown.message.unwrap().contains("unknown action"));
}

#[test]
fn ops_decisions_drop_actor_session_override() {
    let host = FakeHost::default();
    let meta = CallMeta {
        caller: Some("nacho.ui-registry"),
        service: SERVICE,
        method: "ui_action",
    };
    let _ = block_on(api::dispatch(
        &host,
        meta,
        action_req(
            "ops.decide",
            json!({ "id": "op1", "approve": true, "actor_session": "worker" }),
        ),
    ))
    .unwrap();
    let calls = host.owner_calls.lock().unwrap().clone();
    assert_eq!(calls[0].1, json!({ "id": "op1", "approve": true }));
}

#[test]
fn select_actions_reject_unknown_rooms_without_changing_selection() {
    let host = FakeHost::default();
    let meta = || CallMeta {
        caller: Some("nacho.ui-registry"),
        service: SERVICE,
        method: "ui_action",
    };
    for (action, payload) in [
        ("ui.select_room", json!({ "room_id": "ghost" })),
        (
            "ui.select_session",
            json!({ "room_id": "ghost", "session_id": "s1" }),
        ),
    ] {
        let res: UiActionRes =
            decode(block_on(api::dispatch(&host, meta(), action_req(action, payload))).unwrap())
                .unwrap();
        assert!(!res.ok, "{action}");
        assert!(res.message.unwrap().contains("unknown room"));
    }
    assert!(host.events.lock().unwrap().is_empty());
    assert!(host.kv.lock().unwrap().is_empty());
}

#[test]
fn select_session_also_opens_it_in_the_conversation_sidebar() {
    let host = FakeHost::default();
    let meta = CallMeta {
        caller: Some("nacho.ui-registry"),
        service: SERVICE,
        method: "ui_action",
    };
    let res: UiActionRes = decode(
        block_on(api::dispatch(
            &host,
            meta,
            action_req("ui.select_session", json!({ "session_id": "s1" })),
        ))
        .unwrap(),
    )
    .unwrap();
    assert!(res.ok);
    let calls = host.owner_calls.lock().unwrap();
    let (name, input) = calls.last().unwrap();
    assert_eq!(name, "service.ui.sidebar.ui_action");
    assert_eq!(input["action_id"], "select_session");
    assert_eq!(input["payload"]["session_id"], "s1");
}

#[test]
fn get_selection_defaults_to_first_room_and_persists_it() {
    let host = FakeHost::default();
    let first = selection(&host, "dyna.rooms");
    assert_eq!(first.active_room_id.as_deref(), Some("r1"));
    let stored = block_on(store::get_selection(&host)).unwrap();
    assert_eq!(stored.value.active_room_id.as_deref(), Some("r1"));
    assert_eq!(stored.version, 1);
    assert_eq!(selection(&host, "dyna.ops").active_room_id.as_deref(), Some("r1"));
    assert_eq!(block_on(store::get_selection(&host)).unwrap().version, 1);
}
