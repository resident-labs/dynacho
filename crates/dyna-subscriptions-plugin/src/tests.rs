use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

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
    MAX_TIMER_DELAY_MS, PAUSED_BACKOFF_MS, ROOMS_SERVICE, SERVICE, TIMER_ID, TOPIC_FIRED,
    TOPIC_SESSION_CLOSED,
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
    sessions: Mutex<BTreeMap<String, Vec<Value>>>,
    paused_rooms: Mutex<BTreeMap<String, bool>>,
    notices: Mutex<Vec<(String, Option<String>, String)>>,
    timers: Mutex<Vec<ScheduleTimerReq>>,
    cancelled_timers: Mutex<Vec<String>>,
    events: Mutex<Vec<(String, Value)>>,
    deliver_events: Mutex<Vec<(String, Value)>>,
    deliver_lifecycle: Mutex<Vec<(String, Value)>>,
    logs: Mutex<Vec<String>>,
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

    fn set_room_sessions(&self, room_id: &str, entries: Vec<Value>) {
        self.sessions
            .lock()
            .unwrap()
            .insert(room_id.to_owned(), entries);
    }

    fn set_paused(&self, room_id: &str, paused: bool) {
        self.paused_rooms
            .lock()
            .unwrap()
            .insert(room_id.to_owned(), paused);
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
        encode(&KvGetRes { value, version: 0 })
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
    fn list_sessions(&self, input: &Value) -> Value {
        let room_id = input["room_id"].as_str().unwrap_or("");
        let sessions = self
            .sessions
            .lock()
            .unwrap()
            .get(room_id)
            .cloned()
            .unwrap_or_default();
        json!({ "room_id": room_id, "sessions": sessions })
    }

    fn get_room(&self, input: &Value) -> Value {
        let room_id = input["room_id"].as_str().unwrap_or("");
        let paused = self
            .paused_rooms
            .lock()
            .unwrap()
            .get(room_id)
            .copied()
            .unwrap_or(false);
        json!({ "id": room_id, "paused": paused })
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
            (ROOMS_SERVICE, "list_sessions") => Ok(self.list_sessions(&input)),
            (ROOMS_SERVICE, "get_room") => Ok(self.get_room(&input)),
            (ROOMS_SERVICE, "post_notice") => {
                let room_id = input["room_id"].as_str().unwrap_or("").to_owned();
                let target = input["target_session_id"].as_str().map(str::to_owned);
                let text = input["text"].as_str().unwrap_or("").to_owned();
                self.notices.lock().unwrap().push((room_id, target, text));
                Ok(json!({ "ok": true }))
            }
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

fn sess_entry(id: &str, parent: Option<&str>, state: &str) -> Value {
    json!({
        "session": { "id": id, "parent": parent, "state": state },
        "depth": 1,
        "busy": false
    })
}

fn setup_room(host: &MockHost) {
    host.set_room_sessions(
        "r1",
        vec![
            sess_entry("root", None, "open"),
            sess_entry("lead", Some("root"), "open"),
            sess_entry("worker", Some("lead"), "open"),
            sess_entry("peer", Some("root"), "open"),
            sess_entry("closed_s", Some("lead"), "closed"),
        ],
    );
}

fn call(host: &MockHost, caller: Option<&str>, method: &str, input: Value) -> Result<Value, HostError> {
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

    let err = call(&host, Some("dyna.rooms"), "add", json!({"scope": "room", "room_id": "r1", "every": "5m", "wake": "root"})).unwrap_err();
    assert_eq!(err.code, "forbidden");

    let err = call(&host, Some("dyna.rooms"), "add", json!({"scope": "machine", "actor_session": "root", "every": "5m", "wake": "root"})).unwrap_err();
    assert_eq!(err.code, "forbidden");
    assert!(call(&host, Some("dyna.owner"), "add", json!({"scope": "machine", "every": "5m", "wake": "root"})).is_ok());

    let err = call(&host, Some("dyna.rooms"), "add", json!({"scope": "room", "room_id": "r1", "actor_session": "lead", "every": "5m", "wake": "lead"})).unwrap_err();
    assert_eq!(err.code, "forbidden");
    assert!(call(&host, Some("dyna.rooms"), "add", json!({"scope": "room", "room_id": "r1", "actor_session": "root", "every": "5m", "wake": "worker"})).is_ok());

    assert!(call(&host, Some("dyna.rooms"), "add", json!({"scope": "session", "room_id": "r1", "session_id": "worker", "actor_session": "lead", "every": "5m", "wake": "worker"})).is_ok());
    let err = call(&host, Some("dyna.rooms"), "add", json!({"scope": "session", "room_id": "r1", "session_id": "peer", "actor_session": "lead", "every": "5m", "wake": "peer"})).unwrap_err();
    assert_eq!(err.code, "forbidden");
    let err = call(&host, Some("dyna.rooms"), "add", json!({"scope": "session", "room_id": "r1", "session_id": "lead", "actor_session": "lead", "every": "5m", "wake": "peer"})).unwrap_err();
    assert_eq!(err.code, "forbidden");
    let err = call(&host, Some("dyna.owner"), "add", json!({"scope": "room", "room_id": "r1", "every": "5m", "wake": "closed_s"})).unwrap_err();
    assert_eq!(err.code, "invalid_argument");
}

#[test]
fn crud_add_update_set_enabled_list_remove() {
    let host = MockHost::new(10_000);
    setup_room(&host);

    let added: AddRes = decode(call(&host, Some("dyna.owner"), "add", json!({"scope": "room", "room_id": "r1", "every": "5m", "wake": "root", "default": true})).unwrap()).unwrap();
    assert_eq!(added.subscription.next_at_ms, 310_000);

    let err = call(&host, Some("dyna.owner"), "remove", json!({"id": added.subscription.id})).unwrap_err();
    assert_eq!(err.code, "forbidden");

    host.set_now(20_000);
    let updated: UpdateRes = decode(call(&host, Some("dyna.owner"), "update", json!({"id": added.subscription.id, "every": "10m"})).unwrap()).unwrap();
    assert_eq!(updated.subscription.next_at_ms, 620_000);

    let disabled: SetEnabledRes = decode(call(&host, Some("dyna.owner"), "set_enabled", json!({"id": added.subscription.id, "enabled": false})).unwrap()).unwrap();
    assert!(disabled.subscription.disabled && disabled.subscription.next_at_ms == 0);

    host.set_now(30_000);
    let enabled: SetEnabledRes = decode(call(&host, Some("dyna.owner"), "set_enabled", json!({"id": added.subscription.id, "enabled": true})).unwrap()).unwrap();
    assert!(!enabled.subscription.disabled && enabled.subscription.next_at_ms == 630_000);

    let sub2: AddRes = decode(call(&host, Some("dyna.owner"), "add", json!({"scope": "room", "room_id": "r1", "every": "2m", "wake": "root"})).unwrap()).unwrap();
    let listed: ListRes = decode(call(&host, Some("dyna.owner"), "list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert_eq!(listed.subscriptions.len(), 2);

    let removed: RemoveRes = decode(call(&host, Some("dyna.owner"), "remove", json!({"id": sub2.subscription.id})).unwrap()).unwrap();
    assert!(removed.removed);
}

#[test]
fn state_read_write_reset_and_64kib_limit() {
    let host = MockHost::new(1_000);
    setup_room(&host);
    let sub: AddRes = decode(call(&host, Some("dyna.owner"), "add", json!({"scope": "room", "room_id": "r1", "every": "5m", "wake": "root"})).unwrap()).unwrap();
    let id = &sub.subscription.id;

    let set_res: StateRes = decode(call(&host, Some("dyna.owner"), "state", json!({"id": id, "key": "cursor", "value": {"seq": 7}})).unwrap()).unwrap();
    assert_eq!(set_res.value, Some(json!({"seq": 7})));

    let get_one: StateRes = decode(call(&host, Some("dyna.owner"), "state", json!({"id": id, "key": "cursor"})).unwrap()).unwrap();
    assert_eq!(get_one.value, Some(json!({"seq": 7})));

    let get_all: StateRes = decode(call(&host, Some("dyna.owner"), "state", json!({"id": id})).unwrap()).unwrap();
    assert_eq!(get_all.values.unwrap().len(), 1);

    let reset: StateRes = decode(call(&host, Some("dyna.owner"), "state", json!({"id": id, "key": "cursor", "value": null})).unwrap()).unwrap();
    assert_eq!(reset.value, None);
    let after: StateRes = decode(call(&host, Some("dyna.owner"), "state", json!({"id": id})).unwrap()).unwrap();
    assert!(after.values.unwrap().is_empty());

    let huge = "x".repeat(65 * 1024);
    let err = call(&host, Some("dyna.owner"), "state", json!({"id": id, "key": "big", "value": huge})).unwrap_err();
    assert_eq!(err.code, "payload_too_large");
}

#[test]
fn manual_fire_modes_and_limits() {
    let host = MockHost::new(1_000);
    setup_room(&host);
    let sub: AddRes = decode(
        call(
            &host,
            Some("dyna.owner"),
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

    let f1: FireRes = decode(call(&host, Some("dyna.owner"), "fire", json!({"id": id})).unwrap()).unwrap();
    assert_eq!(f1.kind, "hook.due");
    let f2: FireRes = decode(
        call(&host, Some("dyna.owner"), "fire", json!({"id": id, "data": {"k": 1}})).unwrap(),
    )
    .unwrap();
    assert_eq!(f2.kind, "hook.fired");
    let f3: FireRes = decode(
        call(&host, Some("dyna.owner"), "fire", json!({"id": id, "event": {"type": "pr.opened"}})).unwrap(),
    )
    .unwrap();
    assert_eq!(f3.kind, "hook.event");
    assert_eq!(host.notices().len(), 3);

    let both_err = call(
        &host,
        Some("dyna.owner"),
        "fire",
        json!({"id": id, "event": {}, "data": {}}),
    )
    .unwrap_err();
    assert_eq!(both_err.code, "invalid_argument");

    let big = "a".repeat(1024 * 1024 + 32);
    let size_err = call(&host, Some("dyna.owner"), "fire", json!({"id": id, "data": big})).unwrap_err();
    assert_eq!(size_err.code, "payload_too_large");
}

#[test]
fn durable_timer_coalescing_and_restart_recovery() {
    let host = MockHost::new(1_000_000);
    setup_room(&host);

    for _ in 0..70 {
        let _ = call(
            &host,
            Some("dyna.owner"),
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
            Some("dyna.owner"),
            "add",
            json!({"scope": "room", "room_id": "r1", "every": "1m", "wake": "worker"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(fast.subscription.next_at_ms, 1_060_000);

    let restart_now = 1_060_000 + 185_000;
    host.set_now(restart_now);
    let tick: TickRes = decode(call(&host, Some("dyna.owner"), "tick", json!({})).unwrap()).unwrap();
    assert_eq!(tick.fired, 1);

    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].2.contains("late by 185s"));
    assert!(notices[0].2.contains("4 missed slot(s)"));

    let listed: ListRes = decode(call(&host, Some("dyna.owner"), "list", json!({"room_id": "r1"})).unwrap()).unwrap();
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
            Some("dyna.owner"),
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
    let empty_tick: TickRes = decode(call(&host, Some("dyna.owner"), "tick", json!({})).unwrap()).unwrap();
    assert_eq!(empty_tick.fired, 0);
    assert!(host.notices().is_empty());

    let ev: DeliverEventRes = decode(
        call(
            &host,
            Some("dyna.github"),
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
    let listed: ListRes = decode(call(&host, Some("dyna.owner"), "list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert_eq!(listed.subscriptions[0].waiting, 1);

    host.set_now(610_000);
    let flush_tick: TickRes = decode(call(&host, Some("dyna.owner"), "tick", json!({})).unwrap()).unwrap();
    assert_eq!(flush_tick.fired, 1);
    let notices = host.notices();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].2.contains("hook.digest"));
    assert!(notices[0].2.contains("PR #1 opened"));
    let after: ListRes = decode(call(&host, Some("dyna.owner"), "list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert_eq!(after.subscriptions[0].id, sub.subscription.id);
    assert_eq!(after.subscriptions[0].waiting, 0);
}

#[test]
fn service_feed_ingestion_dedup_rate_limit_and_wake() {
    let host = MockHost::new(100_000);
    setup_room(&host);
    let _ = call(&host, Some("dyna.owner"), "add", json!({"scope": "room", "room_id": "r1", "on": ["service.message"], "where": ["service=alerts", "text~down"], "wake": "worker"})).unwrap();

    let bad = call(&host, Some("dyna.owner"), "ingest_feed", json!({"room_id": "r1", "service": "alerts", "msg_id": "m\n1", "author": "mon", "text": "db down"})).unwrap_err();
    assert_eq!(bad.code, "invalid_argument");

    let big_text = "x".repeat(65 * 1024);
    let oversized = call(&host, Some("dyna.owner"), "ingest_feed", json!({"room_id": "r1", "service": "alerts", "msg_id": "m_big", "author": "mon", "text": big_text})).unwrap_err();
    assert_eq!(oversized.code, "payload_too_large");

    let first: IngestFeedRes = decode(call(&host, Some("dyna.owner"), "ingest_feed", json!({"room_id": "r1", "service": "alerts", "msg_id": "m0", "author": "mon", "text": "db down"})).unwrap()).unwrap();
    assert!(!first.duplicate && first.fired == 1);

    let dup: IngestFeedRes = decode(call(&host, Some("dyna.owner"), "ingest_feed", json!({"room_id": "r1", "service": "alerts", "msg_id": "m0", "author": "mon", "text": "db down"})).unwrap()).unwrap();
    assert!(dup.duplicate && dup.fired == 0 && host.notices().len() == 1);

    for i in 1..60 {
        let _ = call(&host, Some("dyna.owner"), "ingest_feed", json!({"room_id": "r1", "service": "alerts", "msg_id": format!("m{i}"), "author": "mon", "text": "ok"})).unwrap();
    }
    let limited = call(&host, Some("dyna.owner"), "ingest_feed", json!({"room_id": "r1", "service": "alerts", "msg_id": "m60", "author": "mon", "text": "ok"})).unwrap_err();
    assert_eq!(limited.code, "rate_limited");
}

#[test]
fn paused_room_defers_scheduled_wake() {
    let host = MockHost::new(10_000);
    setup_room(&host);
    host.set_paused("r1", true);
    let _ = call(
        &host,
        Some("dyna.owner"),
        "add",
        json!({"scope": "room", "room_id": "r1", "every": "1m", "wake": "root"}),
    )
    .unwrap();

    host.set_now(75_000);
    let deferred: TickRes = decode(call(&host, Some("dyna.owner"), "tick", json!({})).unwrap()).unwrap();
    assert_eq!(deferred.fired, 0);
    assert_eq!(deferred.deferred, 1);
    assert_eq!(deferred.next_delay_ms, Some(u64::try_from(PAUSED_BACKOFF_MS).unwrap()));
    assert!(host.notices().is_empty());

    host.set_paused("r1", false);
    host.set_now(90_000);
    let resumed: TickRes = decode(call(&host, Some("dyna.owner"), "tick", json!({})).unwrap()).unwrap();
    assert_eq!(resumed.fired, 1);
    assert!(host.notices()[0].2.contains("late by 20s"));
}

#[test]
fn session_closed_removes_session_and_wake_subscriptions() {
    let host = MockHost::new(10_000);
    setup_room(&host);
    let _ = call(
        &host,
        Some("dyna.owner"),
        "add",
        json!({"scope": "session", "room_id": "r1", "session_id": "worker", "every": "5m", "wake": "root"}),
    )
    .unwrap();
    let _ = call(
        &host,
        Some("dyna.owner"),
        "add",
        json!({"scope": "room", "room_id": "r1", "every": "5m", "wake": "worker"}),
    )
    .unwrap();
    let keep: AddRes = decode(
        call(
            &host,
            Some("dyna.owner"),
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
    let listed: ListRes = decode(call(&host, Some("dyna.owner"), "list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert_eq!(listed.subscriptions.len(), 1);
    assert_eq!(listed.subscriptions[0].id, keep.subscription.id);
}

#[test]
fn caller_policy_enforces_exact_ids_and_fails_closed() {
    let host = MockHost::new(10_000);
    setup_room(&host);

    for method in ["add", "update", "fire", "set_enabled", "state", "list", "remove", "ingest_feed", "deliver_event", "tick", "link_subscription"] {
        assert_eq!(call(&host, None, method, json!({})).unwrap_err().code, "forbidden");
        assert_eq!(call(&host, Some("dyna.unknown"), method, json!({})).unwrap_err().code, "forbidden");
    }

    assert!(call(&host, Some("dyna.ui"), "list", json!({"room_id": "r1"})).is_ok());
    assert!(call(&host, Some("dyna.context"), "list", json!({"room_id": "r1", "actor_session": "root"})).is_ok());
    assert_eq!(call(&host, Some("dyna.owner"), "link_subscription", json!({})).unwrap_err().code, "forbidden");

    let added = call(
        &host,
        Some("dyna.link"),
        "link_subscription",
        json!({
            "session_id": "lead",
            "room_id": "r1",
            "payload": {
                "action": "add",
                "scope": "session",
                "room_id": "spoofed_room",
                "session_id": "lead",
                "actor_session": "root",
                "every": "5m",
                "wake": "lead"
            }
        }),
    )
    .unwrap();
    let parsed: AddRes = decode(added).unwrap();
    assert_eq!(parsed.subscription.room_id, "r1");
    assert_eq!(parsed.subscription.session_id, "lead");
}

#[test]
fn deliver_service_validation_owner_stamping_and_event_dispatch() {
    let host = MockHost::new(10_000);
    setup_room(&host);

    let both = call(&host, Some("dyna.owner"), "add", json!({"scope": "room", "room_id": "r1", "on": ["pr.opened"], "wake": "root", "deliver_service": "service.dyna_workflows"})).unwrap_err();
    assert_eq!(both.code, "invalid_argument");

    let neither = call(&host, Some("dyna.owner"), "add", json!({"scope": "room", "room_id": "r1", "on": ["pr.opened"]})).unwrap_err();
    assert_eq!(neither.code, "invalid_argument");

    let wf_machine = call(&host, Some("dyna.workflows"), "add", json!({"scope": "machine", "on": ["pr.opened"], "deliver_service": "service.dyna_workflows"})).unwrap_err();
    assert_eq!(wf_machine.code, "forbidden");

    let wf_wake = call(&host, Some("dyna.workflows"), "add", json!({"scope": "room", "room_id": "r1", "on": ["pr.opened"], "wake": "root"})).unwrap_err();
    assert_eq!(wf_wake.code, "forbidden");

    let link_deliver = call(&host, Some("dyna.link"), "link_subscription", json!({"room_id": "r1", "session_id": "root", "payload": {"action": "add", "scope": "room", "on": ["pr.opened"], "deliver_service": "service.dyna_workflows"}})).unwrap_err();
    assert_eq!(link_deliver.code, "forbidden");

    let added: AddRes = decode(
        call(
            &host,
            Some("dyna.workflows"),
            "add",
            json!({"scope": "room", "room_id": "r1", "on": ["pr.opened"], "deliver_service": "service.dyna_workflows", "deliver_owner": "spoofed", "key": "pr", "latest": true}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(added.subscription.deliver_service.as_deref(), Some("service.dyna_workflows"));
    assert_eq!(added.subscription.deliver_owner, "dyna.workflows");

    let _ = call(&host, Some("dyna.github"), "deliver_event", json!({"room_id": "r1", "event_type": "pr.opened", "summary": "PR #1", "payload": {"n": 1}})).unwrap();
    let _ = call(&host, Some("dyna.workflows"), "fire", json!({"id": &added.subscription.id, "data": {"manual": true}})).unwrap();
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
            Some("dyna.workflows"),
            "add",
            json!({"scope": "room", "room_id": "r1", "every": "1m", "deliver_service": "service.dyna_workflows"}),
        )
        .unwrap(),
    )
    .unwrap();
    let id = &added.subscription.id;

    host.set_now(75_000);
    let tick: TickRes = decode(call(&host, Some("dyna.owner"), "tick", json!({})).unwrap()).unwrap();
    assert_eq!(tick.fired, 1);
    assert_eq!(host.deliver_events.lock().unwrap()[0].1["event"]["type"], "hook.due");

    let _ = call(&host, Some("dyna.workflows"), "set_enabled", json!({"id": id, "enabled": false})).unwrap();
    let _ = call(&host, Some("dyna.workflows"), "update", json!({"id": id, "every": "2m"})).unwrap();
    let _ = call(&host, Some("dyna.workflows"), "remove", json!({"id": id})).unwrap();

    let lc = host.deliver_lifecycle.lock().unwrap().clone();
    assert_eq!(lc.len(), 3);
    assert_eq!((lc[0].1["action"].as_str(), lc[0].1["enabled"].as_bool()), (Some("set_enabled"), Some(false)));
    assert_eq!(lc[1].1["action"], "update");
    assert_eq!((lc[2].1["action"].as_str(), lc[2].1["enabled"].as_bool()), (Some("remove"), Some(false)));
    assert_eq!(lc[2].1["deliver_owner"], "dyna.workflows");

    let missing: AddRes = decode(
        call(
            &host,
            Some("dyna.workflows"),
            "add",
            json!({"scope": "room", "room_id": "r1", "on": ["x"], "deliver_service": "service.missing_plugin"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(call(&host, Some("dyna.workflows"), "set_enabled", json!({"id": &missing.subscription.id, "enabled": false})).is_ok());
    assert!(call(&host, Some("dyna.workflows"), "remove", json!({"id": &missing.subscription.id})).is_ok());
}

#[test]
fn workflows_caller_policy_on_subscriptions() {
    let host = MockHost::new(10_000);
    setup_room(&host);

    assert!(call(&host, Some("dyna.workflows"), "list", json!({"room_id": "r1"})).is_ok());
    for denied in ["ingest_feed", "deliver_event", "tick", "link_subscription"] {
        assert_eq!(
            call(&host, Some("dyna.workflows"), denied, json!({}))
                .unwrap_err()
                .code,
            "forbidden"
        );
    }
}

#[test]
fn reconcile_sweeps_orphans_and_raises_the_counter_and_listing_skips_bad_records() {
    let host = MockHost::new(10_000);
    setup_room(&host);
    let added: AddRes = decode(
        call(
            &host,
            Some("dyna.owner"),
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
        decode(call(&host, Some("dyna.owner"), "list", json!({"room_id": "r1"})).unwrap()).unwrap();
    assert_eq!(listed.subscriptions.len(), 1);
    assert!(host.logs.lock().unwrap().iter().any(|m| m.contains("sub:sub_bad")));
    let second: AddRes = decode(
        call(
            &host,
            Some("dyna.owner"),
            "add",
            json!({"scope": "room", "room_id": "r1", "every": "5m", "wake": "root"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(second.subscription.id, "sub_2");
}
