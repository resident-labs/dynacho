use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

use nacho_contracts::services;
use nacho_contracts::storage::{KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use serde_json::{Value, json};

use crate::api::{self, CallMeta};
use crate::host::{Gate, Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{LINK_SERVICE, RESP_SERVICE, ROOMS_SERVICE, SERVICE, TOPIC_TRANSFERRED};
use crate::models::{
    GOAL_ITEM_TEXT_LIMIT, GoalItemState, GoalState, ItemGoalRes, JournalGoalRes, ListGoalsRes,
    SetGoalRes,
};

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    sessions: Mutex<Option<Value>>,
    resp_enabled: Mutex<bool>,
    holder: Mutex<Option<String>>,
    resp_calls: Mutex<Vec<(String, Value)>>,
    link_calls: Mutex<Vec<(String, Value)>>,
    now: AtomicI64,
}

impl FakeHost {
    fn with_tree() -> Self {
        let host = Self::default();
        host.now.store(1_000, Ordering::SeqCst);
        *host.resp_enabled.lock().unwrap_or_else(|e| e.into_inner()) = true;
        *host.sessions.lock().unwrap_or_else(|e| e.into_inner()) = Some(json!({
            "sessions": [
                {"session": {"id": "root", "parent": null, "state": "open"}},
                {"session": {"id": "lead", "parent": "root", "state": "open"}},
                {"session": {"id": "worker", "parent": "lead", "state": "open"}},
                {"session": {"id": "peer", "parent": "root", "state": "open"}},
                {"session": {"id": "closing", "parent": "lead", "state": "closing"}}
            ]
        }));
        host
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (ROOMS_SERVICE, "list_sessions") => self
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .ok_or_else(|| HostError::new("service_not_found", "rooms missing")),
            (RESP_SERVICE, _) => {
                if !*self.resp_enabled.lock().unwrap_or_else(|e| e.into_inner()) {
                    return Err(HostError::new("service_not_found", "resp missing"));
                }
                self.resp_calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((method.to_owned(), input));
                let holder = self.holder.lock().unwrap_or_else(|e| e.into_inner()).clone();
                match (method, holder) {
                    ("holder_of", Some(session)) => Ok(json!({"hold": {"session_id": session}})),
                    _ => Ok(json!({ "ok": true })),
                }
            }
            (LINK_SERVICE, _) => {
                self.link_calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((method.to_owned(), input));
                Ok(json!({ "allowed": true }))
            }
            _ => Err(HostError::new("service_not_found", format!("{service}.{method}"))),
        }
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input)?;
        let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let value = guard.get(&(req.namespace, req.key)).cloned();
        encode(&KvGetRes { value, version: 0 })
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let req: KvPutReq = decode(input)?;
        let mut guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert((req.namespace, req.key), req.value);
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

    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

fn call_goals(
    host: &FakeHost,
    caller: Option<&str>,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    block_on(api::dispatch(
        host,
        &Gate::default(),
        CallMeta {
            caller,
            service: SERVICE,
            method,
        },
        input,
    ))
}

#[test]
fn caller_policy_enforces_methods_and_link_goal_stamping() {
    let host = FakeHost::with_tree();
    let set_req = json!({"room_id": "r1", "session": "worker", "text": "ship", "done_when": "tests pass"});
    for denied in [None, Some("evil.plugin")] {
        assert_eq!(call_goals(&host, denied, "set", set_req.clone()).unwrap_err().code, "forbidden");
        assert_eq!(call_goals(&host, denied, "link_goal", json!({})).unwrap_err().code, "forbidden");
    }
    assert_eq!(call_goals(&host, None, "list", json!({"room_id": "r1"})).unwrap_err().code, "forbidden");
    let list_ok: ListGoalsRes = decode(
        call_goals(&host, Some("dyna.ui"), "list", json!({"room_id": "r1"})).unwrap(),
    )
    .unwrap();
    assert!(list_ok.goals.is_empty());

    let linked: SetGoalRes = decode(
        call_goals(
            &host,
            Some("dyna.link"),
            "link_goal",
            json!({
                "room_id": "r1",
                "session_id": "worker",
                "payload": {
                    "action": "set",
                    "room_id": "spoofed_room",
                    "actor_session": "root",
                    "text": "from box",
                    "done_when": "done"
                }
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(linked.goal.room_id, "r1");
    assert_eq!(linked.goal.session.as_deref(), Some("worker"));
}

#[test]
fn set_create_idempotent_client_id_one_goal_per_session_and_root_refusal() {
    let host = FakeHost::with_tree();
    let root_err = call_goals(
        &host,
        Some("dyna.owner"),
        "set",
        json!({"room_id": "r1", "session": "root", "text": "no", "done_when": "no"}),
    )
    .unwrap_err();
    assert!(root_err.message.contains("root holds no goals"));

    let closing_err = call_goals(
        &host,
        Some("dyna.owner"),
        "set",
        json!({"room_id": "r1", "session": "closing", "text": "no", "done_when": "no"}),
    )
    .unwrap_err();
    assert_eq!(closing_err.code, "invalid_input");

    let create = json!({"room_id": "r1", "session": "worker", "text": "build", "done_when": "green", "client_id": "c1"});
    let g1: SetGoalRes = decode(call_goals(&host, Some("dyna.owner"), "set", create.clone()).unwrap()).unwrap();
    let replay: SetGoalRes = decode(call_goals(&host, Some("dyna.owner"), "set", create).unwrap()).unwrap();
    assert_eq!((g1.goal.id.as_str(), replay.goal.id.as_str()), ("g1", "g1"));
    assert_eq!(host.resp_calls.lock().unwrap().len(), 2);

    let dup = call_goals(
        &host,
        Some("dyna.owner"),
        "set",
        json!({"room_id": "r1", "session": "worker", "text": "second", "done_when": "green"}),
    )
    .unwrap_err();
    assert_eq!(dup.code, "already_exists");

    let _: SetGoalRes = decode(
        call_goals(&host, Some("dyna.owner"), "set", json!({"room_id": "r1", "goal": "g1", "text": "build v2"}))
            .unwrap(),
    )
    .unwrap();
    let _: SetGoalRes = decode(
        call_goals(&host, Some("dyna.owner"), "set", json!({"room_id": "r1", "goal": "g1", "session": "lead"}))
            .unwrap(),
    )
    .unwrap();
    let methods: Vec<String> = host.resp_calls.lock().unwrap().iter().map(|(m, _)| m.clone()).collect();
    assert_eq!(methods, vec!["hold", "hold", "progress", "release", "hold"]);
}

#[test]
fn item_two_level_invariants_and_progress_notification() {
    let host = FakeHost::with_tree();
    let _ = call_goals(
        &host,
        Some("dyna.owner"),
        "set",
        json!({"room_id": "r1", "session": "worker", "text": "ship", "done_when": "all done"}),
    )
    .unwrap();
    let p: ItemGoalRes = decode(
        call_goals(&host, Some("dyna.rooms"), "item", json!({"room_id": "r1", "actor_session": "worker", "text": "parent"}))
            .unwrap(),
    )
    .unwrap();
    let c: ItemGoalRes = decode(
        call_goals(&host, Some("dyna.rooms"), "item", json!({"room_id": "r1", "actor_session": "worker", "parent": p.item.number, "text": "child"}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        call_goals(&host, Some("dyna.rooms"), "item", json!({"room_id": "r1", "actor_session": "worker", "parent": c.item.number, "text": "grandchild"}))
            .unwrap_err()
            .code,
        "invalid_input"
    );
    assert_eq!(
        call_goals(&host, Some("dyna.rooms"), "item", json!({"room_id": "r1", "actor_session": "worker", "item": p.item.number, "state": "done"}))
            .unwrap_err()
            .code,
        "invalid_input"
    );
    let _ = call_goals(&host, Some("dyna.rooms"), "item", json!({"room_id": "r1", "actor_session": "worker", "item": p.item.number, "state": "dropped"})).unwrap();
    let reopened: ItemGoalRes = decode(
        call_goals(&host, Some("dyna.rooms"), "item", json!({"room_id": "r1", "actor_session": "worker", "item": c.item.number, "state": "open"}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(reopened.item.state, GoalItemState::Open);
    let listed: ListGoalsRes = decode(call_goals(&host, Some("dyna.owner"), "list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert_eq!(listed.goals[0].items[0].state, GoalItemState::Open);
    assert!(host.resp_calls.lock().unwrap().iter().any(|(m, _)| m == "progress"));
}

#[test]
fn done_open_items_refusal_drop_flag_and_ended_hints() {
    let host = FakeHost::with_tree();
    let _ = call_goals(
        &host,
        Some("dyna.owner"),
        "set",
        json!({"room_id": "r1", "session": "worker", "text": "ship", "done_when": "tests"}),
    )
    .unwrap();
    let _ = call_goals(&host, Some("dyna.rooms"), "item", json!({"room_id": "r1", "actor_session": "worker", "text": "step 1"})).unwrap();

    assert_eq!(
        call_goals(&host, Some("dyna.rooms"), "done", json!({"room_id": "r1", "actor_session": "worker", "summary": "done"}))
            .unwrap_err()
            .code,
        "invalid_input"
    );
    let _ = call_goals(&host, Some("dyna.rooms"), "done", json!({"room_id": "r1", "actor_session": "worker", "summary": "dropped", "drop": true})).unwrap();
    let _ = call_goals(
        &host,
        Some("dyna.owner"),
        "set",
        json!({"room_id": "r1", "session": "worker", "text": "next", "done_when": "ok"}),
    )
    .unwrap();
    let ended_err = call_goals(&host, Some("dyna.rooms"), "item", json!({"room_id": "r1", "goal": "g1", "actor_session": "worker", "text": "late"})).unwrap_err();
    assert_eq!(ended_err.code, "goal_ended");
    assert!(ended_err.message.contains("g2"));
    assert!(host.resp_calls.lock().unwrap().iter().any(|(m, _)| m == "release"));
}

#[test]
fn journal_returns_newest_five_with_older_and_reads_ended_goal() {
    let host = FakeHost::with_tree();
    let _ = call_goals(
        &host,
        Some("dyna.owner"),
        "set",
        json!({"room_id": "r1", "session": "worker", "text": "ship", "done_when": "ok"}),
    )
    .unwrap();
    for i in 1..=7 {
        host.now.store(1_000 + i * 10, Ordering::SeqCst);
        let _: JournalGoalRes = decode(
            call_goals(
                &host,
                Some("dyna.rooms"),
                "journal",
                json!({"room_id": "r1", "actor_session": "worker", "text": format!("note {i}")}),
            )
            .unwrap(),
        )
        .unwrap();
    }
    let read: JournalGoalRes = decode(
        call_goals(&host, Some("dyna.rooms"), "journal", json!({"room_id": "r1", "actor_session": "worker"}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(read.entries.len(), 5);
    assert_eq!(read.older, 2);
    assert_eq!(read.entries[0].text, "note 7");
    assert_eq!(read.entries[4].text, "note 3");

    let _ = call_goals(&host, Some("dyna.rooms"), "done", json!({"room_id": "r1", "actor_session": "worker", "summary": "all good"})).unwrap();
    assert_eq!(
        call_goals(&host, Some("dyna.rooms"), "journal", json!({"room_id": "r1", "goal": "g1", "actor_session": "worker", "text": "late"}))
            .unwrap_err()
            .code,
        "goal_ended"
    );
    let after: JournalGoalRes = decode(
        call_goals(&host, Some("dyna.rooms"), "journal", json!({"room_id": "r1", "goal": "g1", "actor_session": "worker"}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(after.entries.len(), 5);
}

#[test]
fn responsibilities_transferred_handles_move_unheld_and_fold() {
    let host = FakeHost::with_tree();
    let _ = call_goals(&host, Some("dyna.owner"), "set", json!({"room_id": "r1", "session": "worker", "text": "worker goal", "done_when": "ok"})).unwrap();
    block_on(api::on_event(
        &host,
        &Gate::default(),
        TOPIC_TRANSFERRED,
        json!({"to_session_id": "lead", "holds": [{"id": "r1:g1", "kind": "goal", "metadata": {"room_id": "r1", "goal_id": "g1"}}]}),
    ));
    let moved: ListGoalsRes = decode(call_goals(&host, Some("dyna.owner"), "list", json!({"room_id": "r1", "session": "lead"})).unwrap()).unwrap();
    assert_eq!(moved.goals.len(), 1);
    assert_eq!(moved.goals[0].id, "g1");

    let _ = call_goals(&host, Some("dyna.owner"), "set", json!({"room_id": "r1", "session": "peer", "text": "peer goal", "done_when": "ok"})).unwrap();
    block_on(api::on_event(
        &host,
        &Gate::default(),
        TOPIC_TRANSFERRED,
        json!({"to_session_id": "root", "holds": [{"id": "r1:g2", "kind": "goal", "metadata": {"room_id": "r1", "goal_id": "g2"}}]}),
    ));
    let unheld: ListGoalsRes = decode(call_goals(&host, Some("dyna.owner"), "list", json!({"room_id": "r1", "session": "root"})).unwrap()).unwrap();
    assert_eq!(unheld.goals.len(), 1);
    assert_eq!(unheld.goals[0].id, "g2");
    assert!(unheld.goals[0].session.is_none());

    let long_title = "w".repeat(GOAL_ITEM_TEXT_LIMIT + 40);
    let _ = call_goals(&host, Some("dyna.owner"), "set", json!({"room_id": "r1", "session": "worker", "text": long_title, "done_when": "ok"})).unwrap();
    let _ = call_goals(&host, Some("dyna.owner"), "item", json!({"room_id": "r1", "goal": "g3", "text": "leaf task"})).unwrap();
    block_on(api::on_event(
        &host,
        &Gate::default(),
        TOPIC_TRANSFERRED,
        json!({"to_session_id": "lead", "holds": [{"id": "r1:g3", "kind": "goal", "metadata": {"room_id": "r1", "goal_id": "g3"}}]}),
    ));
    let all: ListGoalsRes = decode(call_goals(&host, Some("dyna.owner"), "list", json!({"room_id": "r1", "all": true})).unwrap()).unwrap();
    let folded = all.goals.iter().find(|g| g.id == "g3").unwrap();
    let parent = all.goals.iter().find(|g| g.id == "g1").unwrap();
    assert_eq!(folded.state, GoalState::Dropped);
    assert_eq!(folded.folded_goal, "g1");
    assert_eq!(parent.items[0].text.chars().count(), GOAL_ITEM_TEXT_LIMIT);
    assert_eq!(parent.items[1].text, "leaf task");
    let fold_err = call_goals(&host, Some("dyna.owner"), "item", json!({"room_id": "r1", "goal": "g3", "text": "nope"})).unwrap_err();
    assert!(fold_err.message.contains("folded into g1"));
}

#[test]
fn limits_and_clean_degrade_without_optional_services() {
    let host = FakeHost::default();
    assert_eq!(
        call_goals(&host, Some("dyna.owner"), "set", json!({"room_id": "r1", "session": "s1", "text": "a".repeat(301), "done_when": "ok"}))
            .unwrap_err()
            .code,
        "invalid_input"
    );
    assert_eq!(
        call_goals(&host, Some("dyna.owner"), "set", json!({"room_id": "r1", "session": "s1", "text": "ok", "done_when": "ok", "client_id": "c".repeat(65)}))
            .unwrap_err()
            .code,
        "invalid_input"
    );
    let created: SetGoalRes = decode(
        call_goals(
            &host,
            Some("dyna.owner"),
            "set",
            json!({"room_id": "r1", "session": "s1", "text": "standalone", "done_when": "done"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(created.goal.id, "g1");
    assert_eq!(
        call_goals(&host, Some("dyna.owner"), "item", json!({"room_id": "r1", "goal": "g1", "text": "x".repeat(GOAL_ITEM_TEXT_LIMIT + 1)}))
            .unwrap_err()
            .code,
        "invalid_input"
    );
    let _ = call_goals(
        &host,
        Some("dyna.owner"),
        "done",
        json!({"room_id": "r1", "goal": "g1", "summary": "finished"}),
    )
    .unwrap();
}

#[test]
fn restoring_holds_re_asserts_a_goal_whose_hold_is_missing() {
    let host = FakeHost::with_tree();
    let _ = call_goals(
        &host,
        Some("dyna.owner"),
        "set",
        json!({"room_id": "r1", "session": "worker", "text": "ship", "done_when": "ok"}),
    )
    .unwrap();
    host.resp_calls.lock().unwrap().clear();

    block_on(api::restore_missing_holds(&host, &Gate::default()));

    let calls = host.resp_calls.lock().unwrap();
    let methods: Vec<&str> = calls.iter().map(|(m, _)| m.as_str()).collect();
    assert_eq!(methods, ["holder_of", "hold"]);
    assert_eq!(calls[1].1["session_id"], "worker");
    assert_eq!(calls[1].1["id"], "r1:g1");
}

#[test]
fn restoring_holds_adopts_the_holders_session_when_it_differs() {
    let host = FakeHost::with_tree();
    let _ = call_goals(
        &host,
        Some("dyna.owner"),
        "set",
        json!({"room_id": "r1", "session": "worker", "text": "ship", "done_when": "ok"}),
    )
    .unwrap();
    *host.holder.lock().unwrap() = Some("lead".to_owned());

    block_on(api::restore_missing_holds(&host, &Gate::default()));

    let listed: ListGoalsRes = decode(
        call_goals(&host, Some("dyna.owner"), "list", json!({"room_id": "r1", "session": "lead"}))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(listed.goals.len(), 1);
    assert_eq!(listed.goals[0].session.as_deref(), Some("lead"));
}

#[test]
fn a_replayed_create_re_asserts_the_hold() {
    let host = FakeHost::with_tree();
    let create = json!({
        "room_id": "r1", "session": "worker", "text": "ship", "done_when": "ok", "client_id": "c1"
    });
    let first: SetGoalRes =
        decode(call_goals(&host, Some("dyna.owner"), "set", create.clone()).unwrap()).unwrap();
    host.resp_calls.lock().unwrap().clear();

    let again: SetGoalRes =
        decode(call_goals(&host, Some("dyna.owner"), "set", create).unwrap()).unwrap();

    assert_eq!(first.goal.id, again.goal.id);
    let calls = host.resp_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!((calls[0].0.as_str(), calls[0].1["session_id"].as_str()), ("hold", Some("worker")));
}
