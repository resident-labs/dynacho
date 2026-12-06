use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

use dyna_session_contracts::{
    DeliverReq, DeliverRes, ListNodesReq, ListNodesRes, METHOD_DELIVER, METHOD_LIST_NODES,
    SESSION_INBOX, SESSION_TREE, SessionTreeNode,
};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use nacho_contracts::timer::{CancelTimerReq, ScheduleTimerReq};
use serde_json::{Value, json};

use crate::api::{self, CallMeta};
use crate::domain::parse_duration_ms;
use crate::host::{Gate, Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{
    MAX_TIMER_DELAY_MS, SERVICE, TIMER_ID, TOPIC_FIRED, TOPIC_SESSION_CLOSED,
};
use crate::models::{
    AddRes, DeliverEventRes, EventFields, FireRes, IngestFeedRes, ListRes, RemoveRes,
    SetEnabledRes, StateRes, TickRes, UpdateRes,
};
use crate::where_filter::{matches_where, parse_clause, parse_clauses};

#[derive(Default)]
struct MockHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    now: AtomicI64,
    nodes: Mutex<Vec<SessionTreeNode>>,
    notices: Mutex<Vec<(String, Option<String>, String)>>,
    deliveries: Mutex<Vec<DeliverReq>>,
    timers: Mutex<Vec<ScheduleTimerReq>>,
    cancelled_timers: Mutex<Vec<String>>,
    events: Mutex<Vec<(String, Value)>>,
    deliver_events: Mutex<Vec<(String, Value)>>,
    deliver_lifecycle: Mutex<Vec<(String, Value)>>,
    logs: Mutex<Vec<String>>,
    room_repos: Mutex<BTreeMap<String, Vec<Value>>>,
    gh_prs: Mutex<BTreeMap<String, Vec<Value>>>,
    gh_issues: Mutex<BTreeMap<String, Vec<Value>>>,
    gh_page_size: Mutex<Option<usize>>,
    gh_force_truncated: Mutex<bool>,
    clear_repos_on_gh_call: Mutex<bool>,
    gh_error: Mutex<Option<String>>,
    repos_error: Mutex<Option<String>>,
    deliver_error: Mutex<Option<String>>,
    fail_deliver_session: Mutex<Option<String>>,
    tree_error: Mutex<Option<String>>,
    gh_calls: Mutex<Vec<(String, Value)>>,
}

impl MockHost {
    fn new(now_ms: i64) -> Self {
        Self {
            now: AtomicI64::new(now_ms),
            ..Default::default()
        }
    }

    fn set_now(&self, ms: i64) {
        self.now.store(ms, Ordering::SeqCst);
    }

    fn set_nodes(&self, entries: Vec<SessionTreeNode>) {
        *self.nodes.lock().unwrap() = entries;
    }

    fn notices(&self) -> Vec<(String, Option<String>, String)> {
        self.notices.lock().unwrap().clone()
    }

    fn timers(&self) -> Vec<ScheduleTimerReq> {
        self.timers.lock().unwrap().clone()
    }

    fn events(&self) -> Vec<(String, Value)> {
        self.events.lock().unwrap().clone()
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input)?;
        let guard = self.kv.lock().unwrap();
        let value = guard.get(&(req.namespace, req.key)).cloned();
        encode(&KvGetRes { value })
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let req: KvPutReq = decode(input)?;
        self.kv.lock().unwrap().insert((req.namespace, req.key), req.value);
        Ok(Value::Null)
    }

    fn kv_delete(&self, input: Value) -> Result<Value, HostError> {
        let req: KvDeleteReq = decode(input)?;
        self.kv.lock().unwrap().remove(&(req.namespace, req.key));
        Ok(Value::Null)
    }

    fn kv_list(&self, input: Value) -> Result<Value, HostError> {
        let req: KvListReq = decode(input)?;
        let guard = self.kv.lock().unwrap();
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

impl MockHost {
    fn mock_github(&self, method: &str, input: Value) -> Result<Value, HostError> {
        self.gh_calls
            .lock()
            .unwrap()
            .push((method.to_owned(), input.clone()));
        if *self.clear_repos_on_gh_call.lock().unwrap() {
            self.room_repos.lock().unwrap().clear();
        }
        if let Some(msg) = self.gh_error.lock().unwrap().clone() {
            return Err(HostError::new("github_error", msg));
        }
        let key = format!(
            "{}/{}",
            input["owner"].as_str().unwrap_or_default(),
            input["repo"].as_str().unwrap_or_default()
        );
        if method == "read_pr" || method == "read_issue" {
            let number = input["number"].as_u64().unwrap_or(0);
            let map = if method == "read_pr" { &self.gh_prs } else { &self.gh_issues };
            return map
                .lock()
                .unwrap()
                .get(&key)
                .and_then(|list| list.iter().find(|i| i["number"].as_u64() == Some(number)).cloned())
                .ok_or_else(|| HostError::new("not_found", format!("{method} not found")));
        }
        let state = input["state"].as_str().unwrap_or("open");
        let page = usize::try_from(input["page"].as_u64().unwrap_or(1)).unwrap_or(1).max(1);
        let forced_trunc = *self.gh_force_truncated.lock().unwrap();
        let page_size = self.gh_page_size.lock().unwrap().unwrap_or(100);
        let source = if method == "list_prs" {
            self.gh_prs.lock().unwrap().get(&key).cloned().unwrap_or_default()
        } else {
            self.gh_issues.lock().unwrap().get(&key).cloned().unwrap_or_default()
        };
        let filtered: Vec<Value> = source
            .into_iter()
            .filter(|item| state == "all" || item["state"].as_str() == Some(state))
            .collect();
        let start = (page - 1).saturating_mul(page_size);
        let slice: Vec<Value> = if forced_trunc && page > 1 {
            Vec::new()
        } else {
            filtered.iter().skip(start).take(page_size).cloned().collect()
        };
        let has_more = forced_trunc || start.saturating_add(slice.len()) < filtered.len();
        let field = if method == "list_prs" { "pull_requests" } else { "issues" };
        Ok(json!({
            field: slice,
            "page": page,
            "per_page": page_size,
            "has_more": has_more,
        }))
    }

    fn list_nodes(&self, input: Value) -> Result<Value, HostError> {
        if let Some(msg) = self.tree_error.lock().unwrap().clone() {
            return Err(HostError::new("tree_unavailable", msg));
        }
        let req: ListNodesReq = decode(input)?;
        let nodes = self
            .nodes
            .lock()
            .unwrap()
            .iter()
            .filter(|n| req.scope_id.as_deref().is_none_or(|s| n.scope_id == s))
            .cloned()
            .collect();
        encode(&ListNodesRes { nodes })
    }
    fn mock_deliver(&self, input: Value) -> Result<Value, HostError> {
        let req: DeliverReq = decode(input)?;
        if let Some(msg) = self.deliver_error.lock().unwrap().clone() {
            return Err(HostError::new("deliver_failed", msg));
        }
        if self.fail_deliver_session.lock().unwrap().as_deref() == Some(req.session_id.as_str()) {
            return Err(HostError::new(
                "deliver_failed",
                format!("session {} down", req.session_id),
            ));
        }
        if let Some(dk) = req.dedupe_key.as_deref().filter(|s| !s.is_empty())
            && self
                .deliveries
                .lock()
                .unwrap()
                .iter()
                .any(|d| d.session_id == req.session_id && d.dedupe_key.as_deref() == Some(dk))
        {
            return encode(&DeliverRes {
                delivered: false,
                woke: false,
            });
        }
        self.notices
            .lock()
            .unwrap()
            .push((String::new(), Some(req.session_id.clone()), req.text.clone()));
        let woke = req.wake;
        self.deliveries.lock().unwrap().push(req);
        encode(&DeliverRes {
            delivered: true,
            woke,
        })
    }

    fn mock_list_repos(&self, input: Value) -> Result<Value, HostError> {
        if let Some(msg) = self.repos_error.lock().unwrap().clone() {
            return Err(HostError::new("rooms_unavailable", msg));
        }
        let room_id = input["room_id"].as_str().unwrap_or_default();
        let map = self.room_repos.lock().unwrap();
        let repos: Vec<Value> = if room_id.is_empty() {
            map.values().flatten().cloned().collect()
        } else {
            map.get(room_id).cloned().unwrap_or_default()
        };
        Ok(json!({ "repos": repos }))
    }
}

impl Host for MockHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let res = match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_delete") => self.kv_delete(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (SESSION_TREE, METHOD_LIST_NODES) => self.list_nodes(input),
            (SESSION_INBOX, METHOD_DELIVER) => self.mock_deliver(input),
            (services::TIMER, "schedule") => decode::<ScheduleTimerReq>(input).map(|req| {
                let timer_id = req.timer_id.clone().unwrap_or_default();
                let delay_ms = req.delay_ms;
                self.timers.lock().unwrap().push(req);
                json!({ "timer_id": timer_id, "delay_ms": delay_ms })
            }),
            (services::TIMER, "cancel") => decode::<CancelTimerReq>(input).map(|req| {
                self.cancelled_timers.lock().unwrap().push(req.timer_id);
                json!({ "cancelled": true })
            }),
            (svc, "on_subscription_event") if !svc.starts_with("service.missing") => {
                self.deliver_events
                    .lock()
                    .unwrap()
                    .push((svc.to_owned(), input));
                Ok(json!({ "ok": true }))
            }
            (svc, "on_subscription_lifecycle") if !svc.starts_with("service.missing") => {
                self.deliver_lifecycle
                    .lock()
                    .unwrap()
                    .push((svc.to_owned(), input));
                Ok(json!({ "ok": true }))
            }
            (crate::manifest::ROOMS_SERVICE, "list_repos") => self.mock_list_repos(input),
            (services::GITHUB, "list_prs" | "list_issues" | "read_pr" | "read_issue") => {
                self.mock_github(method, input)
            }
            _ => Err(HostError::new("service_not_found", format!("{service}.{method}"))),
        };
        Box::pin(async move { res })
    }

    fn emit<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<(), HostError>> {
        self.events
            .lock()
            .unwrap()
            .push((topic.to_owned(), data));
        Box::pin(async { Ok(()) })
    }

    fn log(&self, _level: &str, message: &str) {
        self.logs.lock().unwrap().push(message.to_owned());
    }

    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

fn tree_node(id: &str, parent: Option<&str>, ancestors: &[&str], children: &[&str]) -> SessionTreeNode {
    SessionTreeNode {
        session_id: id.to_owned(),
        scope_id: "r1".to_owned(),
        parent_id: parent.map(str::to_owned),
        ancestors: ancestors.iter().map(|s| (*s).to_owned()).collect(),
        children: children.iter().map(|s| (*s).to_owned()).collect(),
        ..SessionTreeNode::default()
    }
}

fn setup_room(host: &MockHost) {
    host.set_nodes(vec![
        tree_node("root", None, &[], &["lead", "peer"]),
        tree_node("lead", Some("root"), &["root"], &["worker"]),
        tree_node("worker", Some("lead"), &["lead", "root"], &[]),
        tree_node("peer", Some("root"), &["root"], &[]),
    ]);
}

fn call_with_gate(
    host: &MockHost,
    gate: &Gate,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    block_on(api::dispatch(
        host,
        gate,
        CallMeta {
            service: SERVICE,
            method,
        },
        input,
    ))
}

fn call(host: &MockHost, method: &str, input: Value) -> Result<Value, HostError> {
    call_with_gate(host, &Gate::default(), method, input)
}

#[test]
fn duration_parsing_and_min_every_enforced() {
    assert_eq!(parse_duration_ms("1m").unwrap(), 60_000);
    assert_eq!(parse_duration_ms("15m").unwrap(), 900_000);
    assert_eq!(parse_duration_ms("1h").unwrap(), 3_600_000);
    assert_eq!(parse_duration_ms("90s").unwrap(), 90_000);
    assert_eq!(parse_duration_ms("24h").unwrap(), 86_400_000);
    assert_eq!(parse_duration_ms("7d").unwrap(), 604_800_000);
    assert!(parse_duration_ms("30s").is_err());
    assert!(parse_duration_ms("").is_err());
    assert!(parse_duration_ms("abc").is_err());
}

#[test]
fn where_filter_parity() {
    let clauses = parse_clauses(&[
        "repo=resident-labs/dynacho".to_owned(),
        "number=42".to_owned(),
        "author=alice".to_owned(),
        "actor!=bot".to_owned(),
        "label=bug,urgent".to_owned(),
        "kind=pr,issue".to_owned(),
        "service=github".to_owned(),
        "text~panic".to_owned(),
    ])
    .unwrap();
    let hit = EventFields {
        repo: "resident-labs/dynacho".to_owned(),
        number: Some(42),
        author: "alice".to_owned(),
        actor: "bob".to_owned(),
        labels: vec!["urgent".to_owned()],
        kind: "pr".to_owned(),
        service: "github".to_owned(),
        text: "Found a PANIC in worker".to_owned(),
    };
    assert!(matches_where(&clauses, &[EventFields::default(), hit.clone()]));

    let missing_actor = EventFields {
        actor: String::new(),
        ..hit.clone()
    };
    assert!(!matches_where(&clauses, &[missing_actor]));

    let neg = parse_clauses(&["kind!=pr,issue".to_owned()]).unwrap();
    assert!(!matches_where(&neg, &[hit]));
    assert!(!matches_where(&neg, &[EventFields::default()]));
    assert!(matches_where(
        &neg,
        &[EventFields {
            kind: "comment".to_owned(),
            ..Default::default()
        }]
    ));

    assert!(parse_clause("").is_err());
    assert!(parse_clause("unknown=1").is_err());
    assert!(parse_clause("text=abc").is_err());
    assert!(parse_clause("repo~abc").is_err());
    assert!(parse_clause("number=xyz").is_err());
    assert!(parse_clause("kind=a,").is_err());
}

#[test]
fn scope_and_authority_rules() {
    let host = MockHost::new(1_000);
    setup_room(&host);

    let err = call(&host, "add", json!({"scope": "machine", "actor_session": "root", "every": "5m", "wake": "root"})).unwrap_err();
    assert_eq!(err.code, "forbidden");
    assert!(call(&host, "add", json!({"scope": "machine", "every": "5m", "wake": "root"})).is_ok());

    let err = call(&host, "add", json!({"scope": "room", "room_id": "r1", "actor_session": "lead", "every": "5m", "wake": "lead"})).unwrap_err();
    assert_eq!(err.code, "forbidden");
    assert!(call(&host, "add", json!({"scope": "room", "room_id": "r1", "actor_session": "root", "every": "5m", "wake": "worker"})).is_ok());

    assert!(call(&host, "add", json!({"scope": "session", "room_id": "r1", "session_id": "worker", "actor_session": "lead", "every": "5m", "wake": "worker"})).is_ok());
    let err = call(&host, "add", json!({"scope": "session", "room_id": "r1", "session_id": "peer", "actor_session": "lead", "every": "5m", "wake": "peer"})).unwrap_err();
    assert_eq!(err.code, "forbidden");
    let err = call(&host, "add", json!({"scope": "session", "room_id": "r1", "session_id": "lead", "actor_session": "lead", "every": "5m", "wake": "peer"})).unwrap_err();
    assert_eq!(err.code, "forbidden");
    let err = call(&host, "add", json!({"scope": "room", "room_id": "r1", "every": "5m", "wake": "closed_s"})).unwrap_err();
    assert_eq!(err.code, "invalid_argument");
}

#[test]
fn crud_add_update_set_enabled_list_remove() {
    let host = MockHost::new(10_000);
    setup_room(&host);

    let added: AddRes = decode(call(&host, "add", json!({"scope": "room", "room_id": "r1", "every": "5m", "wake": "root", "default": true})).unwrap()).unwrap();
    assert_eq!(added.subscription.next_at_ms, 310_000);

    let err = call(&host, "remove", json!({"id": added.subscription.id})).unwrap_err();
    assert_eq!(err.code, "forbidden");

    host.set_now(20_000);
    let updated: UpdateRes = decode(call(&host, "update", json!({"id": added.subscription.id, "every": "10m"})).unwrap()).unwrap();
    assert_eq!(updated.subscription.next_at_ms, 620_000);

    let disabled: SetEnabledRes = decode(call(&host, "set_enabled", json!({"id": added.subscription.id, "enabled": false})).unwrap()).unwrap();
    assert!(disabled.subscription.disabled && disabled.subscription.next_at_ms == 0);

    host.set_now(30_000);
    let enabled: SetEnabledRes = decode(call(&host, "set_enabled", json!({"id": added.subscription.id, "enabled": true})).unwrap()).unwrap();
    assert!(!enabled.subscription.disabled && enabled.subscription.next_at_ms == 630_000);

    let sub2: AddRes = decode(call(&host, "add", json!({"scope": "room", "room_id": "r1", "every": "2m", "wake": "root"})).unwrap()).unwrap();
    let listed: ListRes = decode(call(&host, "list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert_eq!(listed.subscriptions.len(), 2);

    let removed: RemoveRes = decode(call(&host, "remove", json!({"id": sub2.subscription.id})).unwrap()).unwrap();
    assert!(removed.removed);
}

#[test]
fn state_read_write_reset_and_64kib_limit() {
    let host = MockHost::new(1_000);
    setup_room(&host);
    let sub: AddRes = decode(call(&host, "add", json!({"scope": "room", "room_id": "r1", "every": "5m", "wake": "root"})).unwrap()).unwrap();
    let id = &sub.subscription.id;

    let set_res: StateRes = decode(call(&host, "state", json!({"id": id, "key": "cursor", "value": {"seq": 7}})).unwrap()).unwrap();
    assert_eq!(set_res.value, Some(json!({"seq": 7})));

    let get_one: StateRes = decode(call(&host, "state", json!({"id": id, "key": "cursor"})).unwrap()).unwrap();
    assert_eq!(get_one.value, Some(json!({"seq": 7})));

    let get_all: StateRes = decode(call(&host, "state", json!({"id": id})).unwrap()).unwrap();
    assert_eq!(get_all.values.unwrap().len(), 1);

    let reset: StateRes = decode(call(&host, "state", json!({"id": id, "key": "cursor", "value": null})).unwrap()).unwrap();
    assert_eq!(reset.value, None);
    let after: StateRes = decode(call(&host, "state", json!({"id": id})).unwrap()).unwrap();
    assert!(after.values.unwrap().is_empty());

    let huge = "x".repeat(65 * 1024);
    let err = call(&host, "state", json!({"id": id, "key": "big", "value": huge})).unwrap_err();
    assert_eq!(err.code, "payload_too_large");
}

#[test]
fn manual_fire_modes_and_limits() {
    let host = MockHost::new(1_000);
    setup_room(&host);
    let sub: AddRes = decode(
        call(
            &host,
            "add",
            json!({
                "scope": "room",
                "room_id": "r1",
                "on": ["pr.opened"],
                "where": ["repo=never/matches"],
                "wake": "worker"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    let id = &sub.subscription.id;

    let f1: FireRes = decode(call(&host, "fire", json!({"id": id})).unwrap()).unwrap();
    assert_eq!(f1.kind, "hook.due");
    let f2: FireRes = decode(
        call(&host, "fire", json!({"id": id, "data": {"k": 1}})).unwrap(),
    )
    .unwrap();
    assert_eq!(f2.kind, "hook.fired");
    let f3: FireRes = decode(
        call(&host, "fire", json!({"id": id, "event": {"type": "pr.opened"}})).unwrap(),
    )
    .unwrap();
    assert_eq!(f3.kind, "hook.event");
    assert_eq!(host.notices().len(), 3);

    let both_err = call(
        &host,
        "fire",
        json!({"id": id, "event": {}, "data": {}}),
    )
    .unwrap_err();
    assert_eq!(both_err.code, "invalid_argument");

    let big = "a".repeat(1024 * 1024 + 32);
    let size_err = call(&host, "fire", json!({"id": id, "data": big})).unwrap_err();
    assert_eq!(size_err.code, "payload_too_large");
}

#[test]
fn durable_timer_coalescing_and_restart_recovery() {
    let host = MockHost::new(1_000_000);
    setup_room(&host);

    for _ in 0..70 {
        let _ = call(
            &host,
            "add",
            json!({"scope": "room", "room_id": "r1", "every": "7d", "wake": "root"}),
        )
        .unwrap();
    }
    let timers = host.timers();
    assert!(!timers.is_empty());
    assert!(timers.iter().all(|t| t.timer_id.as_deref() == Some(TIMER_ID)));
    assert_eq!(timers.last().unwrap().delay_ms, MAX_TIMER_DELAY_MS);

    let fast: AddRes = decode(
        call(
            &host,
            "add",
            json!({"scope": "room", "room_id": "r1", "every": "1m", "wake": "worker"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(fast.subscription.next_at_ms, 1_060_000);

    let restart_now = 1_060_000 + 185_000;
    host.set_now(restart_now);
    let tick: TickRes = decode(call(&host, "tick", json!({})).unwrap()).unwrap();
    assert_eq!(tick.fired, 1);

    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].2.contains("late by 185s"));
    assert!(notices[0].2.contains("4 missed slot(s)"));

    let listed: ListRes = decode(call(&host, "list", json!({"room_id": "r1"})).unwrap()).unwrap();
    let updated = listed
        .subscriptions
        .iter()
        .find(|s| s.id == fast.subscription.id)
        .unwrap();
    assert_eq!(updated.next_at_ms, 1_060_000 + 4 * 60_000);
    assert_eq!(updated.missed_fires, 3);
    assert!(host.events().iter().any(|(t, d)| t == TOPIC_FIRED && d["missed_slots"] == 4));
}

#[test]
fn digest_buffering_and_flush_on_schedule() {
    let host = MockHost::new(10_000);
    setup_room(&host);
    let sub: AddRes = decode(
        call(
            &host,
            "add",
            json!({
                "scope": "room",
                "room_id": "r1",
                "on": ["pr.opened"],
                "every": "5m",
                "wake": "root"
            }),
        )
        .unwrap(),
    )
    .unwrap();

    host.set_now(310_000);
    let empty_tick: TickRes = decode(call(&host, "tick", json!({})).unwrap()).unwrap();
    assert_eq!(empty_tick.fired, 0);
    assert!(host.notices().is_empty());

    let ev: DeliverEventRes = decode(
        call(
            &host,
            "deliver_event",
            json!({
                "room_id": "r1",
                "event_type": "pr.opened",
                "fields": [{"repo": "resident-labs/dynacho"}],
                "summary": "PR #1 opened",
                "payload": {"number": 1}
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!((ev.matched, ev.fired, ev.buffered), (1, 0, 1));
    let listed: ListRes = decode(call(&host, "list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert_eq!(listed.subscriptions[0].waiting, 1);

    host.set_now(610_000);
    let flush_tick: TickRes = decode(call(&host, "tick", json!({})).unwrap()).unwrap();
    assert_eq!(flush_tick.fired, 1);
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].2.contains("hook.digest"));
    assert!(notices[0].2.contains("PR #1 opened"));
    let after: ListRes = decode(call(&host, "list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert_eq!(after.subscriptions[0].id, sub.subscription.id);
    assert_eq!(after.subscriptions[0].waiting, 0);
}

#[test]
fn service_feed_ingestion_dedup_rate_limit_and_wake() {
    let host = MockHost::new(100_000);
    setup_room(&host);
    let _ = call(&host, "add", json!({"scope": "room", "room_id": "r1", "on": ["service.message"], "where": ["service=alerts", "text~down"], "wake": "worker"})).unwrap();

    let bad = call(&host, "ingest_feed", json!({"room_id": "r1", "service": "alerts", "msg_id": "m\n1", "author": "mon", "text": "db down"})).unwrap_err();
    assert_eq!(bad.code, "invalid_argument");

    let big_text = "x".repeat(65 * 1024);
    let oversized = call(&host, "ingest_feed", json!({"room_id": "r1", "service": "alerts", "msg_id": "m_big", "author": "mon", "text": big_text})).unwrap_err();
    assert_eq!(oversized.code, "payload_too_large");

    let first: IngestFeedRes = decode(call(&host, "ingest_feed", json!({"room_id": "r1", "service": "alerts", "msg_id": "m0", "author": "mon", "text": "db down"})).unwrap()).unwrap();
    assert!(!first.duplicate && first.fired == 1);

    let dup: IngestFeedRes = decode(call(&host, "ingest_feed", json!({"room_id": "r1", "service": "alerts", "msg_id": "m0", "author": "mon", "text": "db down"})).unwrap()).unwrap();
    assert!(dup.duplicate && dup.fired == 0 && host.notices().len() == 1);

    for i in 1..60 {
        let _ = call(&host, "ingest_feed", json!({"room_id": "r1", "service": "alerts", "msg_id": format!("m{i}"), "author": "mon", "text": "ok"})).unwrap();
    }
    let limited = call(&host, "ingest_feed", json!({"room_id": "r1", "service": "alerts", "msg_id": "m60", "author": "mon", "text": "ok"})).unwrap_err();
    assert_eq!(limited.code, "rate_limited");
}

#[test]
fn session_closed_removes_session_and_wake_subscriptions() {
    let host = MockHost::new(10_000);
    setup_room(&host);
    let _ = call(
        &host,
        "add",
        json!({"scope": "session", "room_id": "r1", "session_id": "worker", "every": "5m", "wake": "root"}),
    )
    .unwrap();
    let _ = call(
        &host,
        "add",
        json!({"scope": "room", "room_id": "r1", "every": "5m", "wake": "worker"}),
    )
    .unwrap();
    let keep: AddRes = decode(
        call(
            &host,
            "add",
            json!({"scope": "room", "room_id": "r1", "every": "5m", "wake": "root"}),
        )
        .unwrap(),
    )
    .unwrap();

    block_on(api::on_event(
        &host,
        &Gate::default(),
        TOPIC_SESSION_CLOSED,
        json!({"room_id": "r1", "closed": ["worker"]}),
    ));
    let listed: ListRes = decode(call(&host, "list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert_eq!(listed.subscriptions.len(), 1);
    assert_eq!(listed.subscriptions[0].id, keep.subscription.id);
}

#[test]
fn deliver_service_validation_owner_stamping_and_event_dispatch() {
    let host = MockHost::new(10_000);
    setup_room(&host);

    let both = call(&host, "add", json!({"scope": "room", "room_id": "r1", "on": ["pr.opened"], "wake": "root", "deliver_service": "service.dyna_workflows"})).unwrap_err();
    assert_eq!(both.code, "invalid_argument");

    let neither = call(&host, "add", json!({"scope": "room", "room_id": "r1", "on": ["pr.opened"]})).unwrap_err();
    assert_eq!(neither.code, "invalid_argument");

    let added: AddRes = decode(
        call(
            &host,
            "add",
            json!({"scope": "room", "room_id": "r1", "on": ["pr.opened"], "deliver_service": "service.dyna_workflows", "deliver_owner": "dyna.workflows", "key": "pr", "latest": true}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(added.subscription.deliver_service.as_deref(), Some("service.dyna_workflows"));
    assert_eq!(added.subscription.deliver_owner, "dyna.workflows");

    let _ = call(&host, "deliver_event", json!({"room_id": "r1", "event_type": "pr.opened", "summary": "PR #1", "payload": {"n": 1}})).unwrap();
    let _ = call(&host, "fire", json!({"id": &added.subscription.id, "data": {"manual": true}})).unwrap();
    assert!(host.notices().is_empty());

    let evs = host.deliver_events.lock().unwrap().clone();
    assert_eq!(evs.len(), 2);
    assert_eq!(evs[0].0, "service.dyna_workflows");
    assert_eq!(evs[0].1["deliver_owner"], "dyna.workflows");
    assert_eq!(evs[0].1["key"], "pr");
    assert_eq!(evs[0].1["latest"], true);
    assert_eq!(evs[1].1["event"]["type"], "hook.fired");
}

#[test]
fn deliver_service_lifecycle_due_fire_and_missing_service_degradation() {
    let host = MockHost::new(10_000);
    setup_room(&host);

    let added: AddRes = decode(
        call(
            &host,
            "add",
            json!({"scope": "room", "room_id": "r1", "every": "1m", "deliver_service": "service.dyna_workflows", "deliver_owner": "dyna.workflows"}),
        )
        .unwrap(),
    )
    .unwrap();
    let id = &added.subscription.id;

    host.set_now(75_000);
    let tick: TickRes = decode(call(&host, "tick", json!({})).unwrap()).unwrap();
    assert_eq!(tick.fired, 1);
    assert_eq!(host.deliver_events.lock().unwrap()[0].1["event"]["type"], "hook.due");

    let _ = call(&host, "set_enabled", json!({"id": id, "enabled": false})).unwrap();
    let _ = call(&host, "update", json!({"id": id, "every": "2m"})).unwrap();
    let _ = call(&host, "remove", json!({"id": id})).unwrap();

    let lc = host.deliver_lifecycle.lock().unwrap().clone();
    assert_eq!(lc.len(), 3);
    assert_eq!((lc[0].1["action"].as_str(), lc[0].1["enabled"].as_bool()), (Some("set_enabled"), Some(false)));
    assert_eq!(lc[1].1["action"], "update");
    assert_eq!((lc[2].1["action"].as_str(), lc[2].1["enabled"].as_bool()), (Some("remove"), Some(false)));
    assert_eq!(lc[2].1["deliver_owner"], "dyna.workflows");

    let missing: AddRes = decode(
        call(
            &host,
            "add",
            json!({"scope": "room", "room_id": "r1", "on": ["x"], "deliver_service": "service.missing_plugin", "deliver_owner": "dyna.workflows"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(call(&host, "set_enabled", json!({"id": &missing.subscription.id, "enabled": false})).is_ok());
    assert!(call(&host, "remove", json!({"id": &missing.subscription.id})).is_ok());
}

#[test]
fn reconcile_sweeps_orphans_and_raises_the_counter_and_listing_skips_bad_records() {
    let host = MockHost::new(10_000);
    setup_room(&host);
    let added: AddRes = decode(
        call(
            &host,
            "add",
            json!({"scope": "room", "room_id": "r1", "every": "5m", "wake": "root"}),
        )
        .unwrap(),
    )
    .unwrap();
    let sub_id = added.subscription.id.clone();
    {
        let mut kv = host.kv.lock().unwrap();
        kv.insert(("dyna_subs_state".to_owned(), "state:sub_99".to_owned()), json!({}));
        kv.insert(("dyna_subs_digest".to_owned(), "digest:sub_99".to_owned()), json!({}));
        kv.insert(("dyna_subs_state".to_owned(), format!("state:{sub_id}")), json!({}));
        kv.insert(("dyna_subs_records".to_owned(), "sub:sub_bad".to_owned()), json!("garbage"));
        kv.insert(("dyna_subs_state".to_owned(), "state:sub_bad".to_owned()), json!({}));
        kv.insert(("dyna_subs_digest".to_owned(), "digest:sub_bad".to_owned()), json!({}));
        kv.remove(&("dyna_subs_index".to_owned(), "index".to_owned()));
    }

    block_on(api::reconcile_storage(&host, &Gate::default())).unwrap();

    {
        let kv = host.kv.lock().unwrap();
        assert!(!kv.contains_key(&("dyna_subs_state".to_owned(), "state:sub_99".to_owned())));
        assert!(!kv.contains_key(&("dyna_subs_digest".to_owned(), "digest:sub_99".to_owned())));
        assert!(kv.contains_key(&("dyna_subs_state".to_owned(), format!("state:{sub_id}"))));
        assert!(kv.contains_key(&("dyna_subs_state".to_owned(), "state:sub_bad".to_owned())));
        assert!(kv.contains_key(&("dyna_subs_digest".to_owned(), "digest:sub_bad".to_owned())));
        assert_eq!(kv[&("dyna_subs_index".to_owned(), "index".to_owned())]["next_seq"], 1);
    }
    let listed: ListRes =
        decode(call(&host, "list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert_eq!(listed.subscriptions.len(), 1);
    assert!(host.logs.lock().unwrap().iter().any(|m| m.contains("sub:sub_bad")));
    let second: AddRes = decode(
        call(
            &host,
            "add",
            json!({"scope": "room", "room_id": "r1", "every": "5m", "wake": "root"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(second.subscription.id, "sub_2");
}

#[test]
fn immediate_flag_set_only_for_hook_wakes() {
    let host = MockHost::new(1_000);
    setup_room(&host);
    let hook: AddRes = decode(
        call(&host, "add", json!({"scope": "room", "room_id": "r1", "on": ["pr.opened"], "wake": "worker"}))
            .unwrap(),
    )
    .unwrap();
    let _ = call(&host, "add", json!({"scope": "room", "room_id": "r1", "on": ["service.message"], "wake": "worker"})).unwrap();
    let _ = call(&host, "add", json!({"scope": "room", "room_id": "r1", "every": "1m", "wake": "worker"})).unwrap();

    let _ = call(&host, "deliver_event", json!({"room_id": "r1", "event_type": "pr.opened", "summary": "PR #1"})).unwrap();
    let _ = call(&host, "fire", json!({"id": hook.subscription.id, "event": "hook.manual"})).unwrap();
    let _ = call(&host, "ingest_feed", json!({"room_id": "r1", "service": "alerts", "msg_id": "m1", "author": "mon", "text": "ping"})).unwrap();
    host.set_now(62_000);
    let _ = call(&host, "tick", json!({})).unwrap();

    let flags: Vec<bool> = host.deliveries.lock().unwrap().iter().map(|d| d.immediate).collect();
    assert_eq!(flags, vec![true, true, false, false]);
}

mod github_poll;
