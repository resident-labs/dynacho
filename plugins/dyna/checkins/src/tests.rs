use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

use dyna_session_contracts::{
    DeliverReq, DeliverRes, ListNodesReq, ListNodesRes, METHOD_DELIVER, METHOD_LIST_NODES,
    SESSION_INBOX, SESSION_TREE, SessionTreeNode,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use serde_json::{Value, json};

use crate::api::{self, CallMeta};
use crate::host::{Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{RESP_SERVICE, SERVICE};
use crate::models::{CheckinState, CheckinsConfig, StatusRes, TickRes};
use crate::plan::{self, EscalationTarget, SessionSnapshot};

#[derive(Default)]
struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    nodes: Mutex<Option<Vec<SessionTreeNode>>>,
    holds: Mutex<Option<BTreeMap<String, Vec<Value>>>>,
    deliveries: Mutex<Vec<DeliverReq>>,
    now: AtomicI64,
}

impl FakeHost {
    fn handle(&self, service: &str, method: &str, input: Value) -> Result<Value, HostError> {
        match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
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
            (RESP_SERVICE, "list") => {
                let sid = input["session_id"].as_str().unwrap_or_default();
                let guard = self.holds.lock().unwrap_or_else(|e| e.into_inner());
                let Some(map) = guard.as_ref() else {
                    return Err(HostError::new("service_not_found", "resp missing"));
                };
                let list = map.get(sid).cloned().unwrap_or_default();
                Ok(json!({ "holds": list }))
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
        self.kv
            .lock()
            .unwrap_or_else(|e| e.into_inner())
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
    let p1 = plan::plan_room(&busy_child, now, &cfg);
    assert!(p1.checkins.is_empty() && p1.escalations.is_empty());

    let fresh_child = vec![
        snap("root", None, false, Some(stale)),
        snap("child", Some("root"), false, Some(fresh)),
    ];
    let p2 = plan::plan_room(&fresh_child, now, &cfg);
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
    let p1 = plan::plan_room(&sessions, now, &cfg);
    assert_eq!(p1.checkins.len(), 3);
    assert!(p1.escalations.is_empty());

    for s in &mut sessions {
        if let Some(st) = p1.state_updates.get(&s.id) {
            s.state = st.clone();
        }
    }
    let before_esc = plan::plan_room(&sessions, now + cfg.escalate_ms - 1_000, &cfg);
    assert!(before_esc.checkins.is_empty() && before_esc.escalations.is_empty());

    let at_esc = plan::plan_room(&sessions, now + cfg.escalate_ms, &cfg);
    assert_eq!(at_esc.escalations.len(), 2);
    assert_eq!(at_esc.escalations[0].target, EscalationTarget::OwnerFeed);
    assert_eq!(at_esc.escalations[0].sessions, vec!["root"]);
    assert_eq!(
        at_esc.escalations[1].target,
        EscalationTarget::Parent("root".to_owned())
    );
    assert_eq!(at_esc.escalations[1].sessions, vec!["older", "newer"]);
}

#[test]
fn pure_recovery_resets_state_on_progress_or_cleared_holds() {
    let cfg = CheckinsConfig::default();
    let now = 50_000_000i64;
    let mut s = snap("worker", Some("root"), false, Some(now - 5_000));
    s.state = CheckinState {
        told_count: 1,
        last_checkin_ms: now - 100_000,
        last_escalated_ms: 0,
        last_progress_seen_ms: now - cfg.stall_ms - 100_000,
    };
    let p = plan::plan_room(&[s], now, &cfg);
    assert!(p.checkins.is_empty() && p.escalations.is_empty());
    assert_eq!(p.state_updates.get("worker"), Some(&CheckinState::default()));

    let mut cleared = snap("worker", Some("root"), false, None);
    cleared.state.told_count = 2;
    let p2 = plan::plan_room(&[cleared], now, &cfg);
    assert_eq!(p2.state_updates.get("worker"), Some(&CheckinState::default()));
}

fn dispatch_tick(cfg: &CheckinsConfig, host: &FakeHost) -> Result<Value, HostError> {
    block_on(api::dispatch(
        cfg,
        host,
        CallMeta {
            service: SERVICE,
            method: "tick",
        },
        json!({}),
    ))
}

#[test]
fn tick_degrades_without_deps() {
    let cfg = CheckinsConfig::default();
    let host = FakeHost::default();
    let no_deps: TickRes = decode(dispatch_tick(&cfg, &host).unwrap()).unwrap();
    assert_eq!(
        no_deps,
        TickRes {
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
    let mut holds = BTreeMap::new();
    holds.insert("sp".to_owned(), vec![json!({"last_progress_at_ms": 1})]);
    holds.insert("so".to_owned(), vec![json!({"last_progress_at_ms": 1})]);
    *host.holds.lock().unwrap() = Some(holds);

    let res: TickRes = decode(
        block_on(api::dispatch(
            &cfg,
            &host,
            CallMeta { service: SERVICE, method: "tick" },
            json!({ "room_id": "r_open" }),
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res, TickRes { checkins_sent: 1, escalations_sent: 0 });
    let deliveries = host.deliveries.lock().unwrap().clone();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].session_id, "so");
    assert!(!deliveries[0].immediate);
    let status: StatusRes = decode(
        block_on(api::dispatch(
            &cfg,
            &host,
            CallMeta { service: SERVICE, method: "status" },
            json!({"session_id": "so"}),
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(status.state.told_count, 1);
}
