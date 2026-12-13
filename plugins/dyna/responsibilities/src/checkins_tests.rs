#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

use dyna_session_contracts::{
    DeliverReq, DeliverRes, ListNodesReq, ListNodesRes, METHOD_DELIVER, METHOD_LIST_NODES,
    SESSION_INBOX, SESSION_TREE, SessionTreeNode,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use serde_json::{Value, json};

use crate::api::{self, CallMeta};
use crate::checkins_plan::{self, EscalationTarget, SessionSnapshot};
use crate::host::{Gate, Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::SERVICE;
use crate::models::{
    CheckinState, CheckinStatusRes, CheckinTickRes, CheckinsConfig, HoldRecord,
};
use crate::store::NS_HOLDS;

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    nodes: Mutex<Option<Vec<SessionTreeNode>>>,
    deliveries: Mutex<Vec<DeliverReq>>,
    now: AtomicI64,
    inbox_replies: Mutex<BTreeMap<String, Result<Value, HostError>>>,
}

impl FakeHost {
    fn seed_hold(&self, session_id: &str, id: &str, last_progress_at_ms: i64) {
        let hold = HoldRecord {
            id: id.to_owned(),
            kind: "goal".to_owned(),
            owner_plugin: "test".to_owned(),
            session_id: session_id.to_owned(),
            label: "work".to_owned(),
            created_at_ms: last_progress_at_ms,
            last_progress_at_ms,
            metadata: json!({}),
        };
        self.kv.lock().unwrap().insert(
            (NS_HOLDS.to_owned(), format!("hold:goal:{id}")),
            serde_json::to_value(&hold).unwrap(),
        );
    }

    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            (SESSION_TREE, METHOD_LIST_NODES) => {
                let req: ListNodesReq = decode(input)?;
                let all = self
                    .nodes
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                    .ok_or_else(|| HostError::new("service_not_found", "session_tree missing"))?;
                let nodes = match req.scope_id.as_deref() {
                    Some(scope) => all.into_iter().filter(|n| n.scope_id == scope).collect(),
                    None => all,
                };
                encode(&ListNodesRes { nodes })
            }
            (SESSION_INBOX, METHOD_DELIVER) => {
                let req: DeliverReq = decode(input)?;
                if let Some(reply) = self.inbox_replies.lock().unwrap().get(&req.session_id) {
                    return reply.clone();
                }
                let woke = req.wake;
                self.deliveries
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(req);
                encode(&DeliverRes {
                    delivered: true,
                    woke,
                })
            }
            _ => Err(HostError::new(
                "service_not_found",
                format!("{service}.{method}"),
            )),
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
        self.kv
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((req.namespace, req.key), req.value);
        Ok(json!({ "ok": true }))
    }

    fn kv_list(&self, input: Value) -> Result<Value, HostError> {
        let req: KvListReq = decode(input)?;
        let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let entries = guard
            .iter()
            .filter(|((ns, k), _)| ns == &req.namespace && k.starts_with(&req.prefix))
            .map(|((_, k), v)| KvEntry {
                key: k.clone(),
                value: v.clone(),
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

    fn emit_intercept<'a>(
        &'a self,
        _topic: &'a str,
        _data: Value,
    ) -> HostFuture<'a, Result<Option<Value>, HostError>> {
        Box::pin(async { Ok(None) })
    }

    fn emit<'a>(&'a self, _topic: &'a str, _data: Value) -> HostFuture<'a, Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }

    fn log(&self, _level: &str, _message: &str) {}

    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

fn snap(id: &str, parent: Option<&str>, busy: bool, progress_ms: Option<i64>) -> SessionSnapshot {
    SessionSnapshot {
        id: id.to_owned(),
        name: id.to_owned(),
        parent: parent.map(str::to_owned),
        open: true,
        busy,
        holds_count: usize::from(progress_ms.is_some()),
        latest_progress_ms: progress_ms,
        state: CheckinState::default(),
    }
}

#[test]
fn pure_stall_excuse_by_busy_or_fresh_descendant() {
    let cfg = CheckinsConfig::default();
    let now = 10_000_000i64;
    let stale = now - cfg.stall_ms - 1_000;
    let fresh = now - cfg.stall_ms + 60_000;

    let busy_child = vec![
        snap("root", None, false, Some(stale)),
        snap("child", Some("root"), true, Some(stale)),
    ];
    let p1 = checkins_plan::plan_room(&busy_child, now, &cfg);
    assert!(p1.checkins.is_empty() && p1.escalations.is_empty());

    let fresh_child = vec![
        snap("root", None, false, Some(stale)),
        snap("child", Some("root"), false, Some(fresh)),
    ];
    let p2 = checkins_plan::plan_room(&fresh_child, now, &cfg);
    assert!(p2.checkins.is_empty() && p2.escalations.is_empty());
}

#[test]
fn pure_checkin_rate_limit_escalation_grouping_stalest_first_and_root_feed() {
    let cfg = CheckinsConfig::default();
    let now = 100_000_000i64;
    let t_older = now - cfg.stall_ms - 120_000;
    let t_newer = now - cfg.stall_ms - 10_000;

    let mut sessions = vec![
        snap("root", None, false, Some(t_newer)),
        snap("older", Some("root"), false, Some(t_older)),
        snap("newer", Some("root"), false, Some(t_newer)),
    ];
    let p1 = checkins_plan::plan_room(&sessions, now, &cfg);
    assert_eq!(p1.checkins.len(), 3);
    assert!(p1.escalations.is_empty());

    for s in &mut sessions {
        if let Some(st) = p1.state_updates.get(&s.id) {
            s.state = st.clone();
        }
    }
    let before_esc = checkins_plan::plan_room(&sessions, now + cfg.escalate_ms - 1_000, &cfg);
    assert!(before_esc.checkins.is_empty() && before_esc.escalations.is_empty());

    let at_esc = checkins_plan::plan_room(&sessions, now + cfg.escalate_ms, &cfg);
    assert_eq!(at_esc.escalations.len(), 2);
    assert_eq!(at_esc.escalations[0].target, EscalationTarget::OwnerFeed);
    assert_eq!(at_esc.escalations[0].sessions.len(), 1);
    assert_eq!(at_esc.escalations[0].sessions[0].0, "root");
    assert_eq!(
        at_esc.escalations[1].target,
        EscalationTarget::Parent("root".to_owned())
    );
    let children = &at_esc.escalations[1].sessions;
    assert_eq!(children.len(), 2);
    assert_eq!(children[0].0, "older");
    assert_eq!(children[1].0, "newer");
}

#[test]
fn pure_recovery_resets_state_on_progress_or_cleared_holds() {
    let cfg = CheckinsConfig::default();
    let now = 50_000_000i64;
    let mut s = snap("worker", Some("root"), false, Some(now - 5_000));
    s.state = CheckinState {
        told_count: 2,
        last_checkin_ms: now - 100_000,
        last_escalated_ms: now - 50_000,
        escalation_delivered: true,
        last_progress_seen_ms: now - cfg.stall_ms - 100_000,
    };
    let mut cleared = snap("worker", Some("root"), false, None);
    cleared.state = s.state.clone();
    let p = checkins_plan::plan_room(std::slice::from_ref(&s), now, &cfg);
    assert!(p.checkins.is_empty() && p.escalations.is_empty());
    assert_eq!(
        p.state_updates.get("worker"),
        Some(&CheckinState::default())
    );

    s.state = p.state_updates["worker"].clone();
    let later = now + cfg.stall_ms;
    let checkin = checkins_plan::plan_room(std::slice::from_ref(&s), later, &cfg);
    assert_eq!(checkin.checkins.len(), 1);
    s.state = checkin.state_updates["worker"].clone();
    let restalled = checkins_plan::plan_room(&[s], later + cfg.escalate_ms, &cfg);
    assert_eq!(restalled.escalations.len(), 1);

    let p2 = checkins_plan::plan_room(&[cleared], now, &cfg);
    assert_eq!(
        p2.state_updates.get("worker"),
        Some(&CheckinState::default())
    );
}

fn dispatch_tick(cfg: &CheckinsConfig, host: &FakeHost, input: Value) -> Result<Value, HostError> {
    block_on(api::dispatch(
        host,
        &Gate::default(),
        cfg,
        CallMeta {
            service: SERVICE,
            method: "checkin_tick",
        },
        input,
    ))
}

#[test]
fn tick_degrades_without_deps() {
    let cfg = CheckinsConfig::default();
    let host = FakeHost::default();
    let no_deps: CheckinTickRes = decode(dispatch_tick(&cfg, &host, json!({})).unwrap()).unwrap();
    assert_eq!(
        no_deps,
        CheckinTickRes {
            checkins_sent: 0,
            escalations_sent: 0,
        }
    );
}

fn tree_node(id: &str, scope_id: &str) -> SessionTreeNode {
    SessionTreeNode {
        session_id: id.to_owned(),
        scope_id: scope_id.to_owned(),
        parent_id: None,
        ancestors: Vec::new(),
        children: Vec::new(),
        ..SessionTreeNode::default()
    }
}

#[test]
fn tick_filters_scope_delivers_via_inbox_and_persists_state() {
    let cfg = CheckinsConfig {
        stall_ms: 1_000,
        checkin_interval_ms: 1_000,
        escalate_ms: 2_000,
        tick_interval_ms: 60_000,
    };
    let host = FakeHost::default();
    host.now.store(100_000, Ordering::SeqCst);
    *host.nodes.lock().unwrap() = Some(vec![tree_node("sp", "r_other"), tree_node("so", "r_open")]);
    host.seed_hold("sp", "h1", 1);
    host.seed_hold("so", "h2", 1);

    let res: CheckinTickRes =
        decode(dispatch_tick(&cfg, &host, json!({ "room_id": "r_open" })).unwrap()).unwrap();
    assert_eq!(
        res,
        CheckinTickRes {
            checkins_sent: 1,
            escalations_sent: 0,
        }
    );
    let deliveries = host.deliveries.lock().unwrap().clone();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].session_id, "so");
    assert!(!deliveries[0].immediate);
    let status: CheckinStatusRes = decode(
        block_on(api::dispatch(
            &host,
            &Gate::default(),
            &cfg,
            CallMeta {
                service: SERVICE,
                method: "checkin_status",
            },
            json!({ "session_id": "so" }),
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(status.state.told_count, 1);
}

#[test]
fn tick_retries_only_unacknowledged_owner_feed_escalations() {
    let cfg = CheckinsConfig::default();
    let host = FakeHost::default();
    *host.nodes.lock().unwrap() = Some(vec![tree_node("a", "room"), tree_node("b", "room")]);
    host.seed_hold("a", "h1", 1);
    host.seed_hold("b", "h2", 1);
    let start = cfg.stall_ms + 1;
    let tick = |now| {
        host.now.store(now, Ordering::SeqCst);
        decode::<CheckinTickRes>(dispatch_tick(&cfg, &host, json!({})).unwrap()).unwrap()
    };
    assert_eq!(tick(start).checkins_sent, 2);
    host.deliveries.lock().unwrap().clear();
    host.inbox_replies.lock().unwrap().insert(
        "b".to_owned(),
        encode(&DeliverRes {
            delivered: false,
            woke: false,
        }),
    );
    let due = start + cfg.escalate_ms;
    assert_eq!(tick(due).escalations_sent, 1);
    host.inbox_replies.lock().unwrap().clear();
    assert_eq!(tick(due + 1).escalations_sent, 1);
    assert_eq!(
        tick(due + 50 * cfg.escalate_ms),
        CheckinTickRes {
            checkins_sent: 0,
            escalations_sent: 0,
        }
    );
    let delivered = host.deliveries.lock().unwrap();
    assert_eq!(delivered.len(), 2);
    assert_eq!(delivered[0].session_id, "a");
    assert_eq!(delivered[1].session_id, "b");
    assert!(delivered.iter().all(|notice| !notice.wake));
}

#[test]
fn tick_retries_grouped_parent_escalation_after_inbox_failures() {
    let cfg = CheckinsConfig::default();
    let host = FakeHost::default();
    let mut children = vec![tree_node("a", "room"), tree_node("b", "room")];
    for child in &mut children {
        child.parent_id = Some("parent".to_owned());
        host.seed_hold(&child.session_id, &child.session_id, 1);
    }
    *host.nodes.lock().unwrap() = Some(children);
    let tick = |now| {
        host.now.store(now, Ordering::SeqCst);
        dispatch_tick(&cfg, &host, json!({})).and_then(decode::<CheckinTickRes>)
    };
    let start = cfg.stall_ms + 1;
    assert_eq!(tick(start).unwrap().checkins_sent, 2);
    let fail = |code| {
        host.inbox_replies.lock().unwrap().insert(
            "parent".to_owned(),
            Err(HostError::new(code, "failed to deliver notice")),
        );
    };
    let due = start + cfg.escalate_ms;
    fail("service_not_found");
    assert_eq!(tick(due).unwrap().escalations_sent, 0);
    fail("inbox_unavailable");
    assert_eq!(tick(due + 1).unwrap_err().code, "inbox_unavailable");
    host.inbox_replies.lock().unwrap().clear();
    assert_eq!(tick(due + 2).unwrap().escalations_sent, 1);
    assert_eq!(
        tick(due + 50 * cfg.escalate_ms).unwrap().escalations_sent,
        0
    );
    let delivered = host.deliveries.lock().unwrap();
    assert_eq!(delivered.len(), 3);
    assert_eq!(delivered[2].session_id, "parent");
    assert!(delivered[2].wake);
    assert!(delivered[2].text.contains("- a:"));
    assert!(delivered[2].text.contains("- b:"));
}

#[test]
fn tick_confirms_a_legacy_escalation_once_after_its_retry_interval() {
    let cfg = CheckinsConfig::default();
    let host = FakeHost::default();
    *host.nodes.lock().unwrap() = Some(vec![tree_node("worker", "room")]);
    host.seed_hold("worker", "task", 1);
    let checkin = cfg.stall_ms + 1;
    let attempted = checkin + cfg.escalate_ms;
    host.kv.lock().unwrap().insert(
        (
            crate::store::NS_CHECKINS_SESS.to_owned(),
            "sess:worker".to_owned(),
        ),
        json!({
            "told_count": 2,
            "last_checkin_ms": checkin,
            "last_escalated_ms": attempted,
            "last_progress_seen_ms": 1,
        }),
    );
    let tick = |now| {
        host.now.store(now, Ordering::SeqCst);
        decode::<CheckinTickRes>(dispatch_tick(&cfg, &host, json!({})).unwrap()).unwrap()
    };
    let due = attempted + cfg.escalate_ms;
    assert_eq!(tick(due - 1).escalations_sent, 0);
    assert_eq!(tick(due).escalations_sent, 1);
    assert_eq!(tick(due + 50 * cfg.escalate_ms).escalations_sent, 0);
    assert_eq!(host.deliveries.lock().unwrap().len(), 1);
}
