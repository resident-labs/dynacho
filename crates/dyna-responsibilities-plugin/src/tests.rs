use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvConflict, KvGetReq, KvGetRes};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, TOPIC_TRANSFER, TOPIC_TRANSFERRED, VERSION,
};
use crate::models::{HoldRes, ListRes, ProgressRes, ReleaseRes, TransferRes, TransferredEvent};

type InterceptFn = Box<dyn Fn(&str, Value) -> Option<Value> + Send + Sync>;

struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), (Value, u64)>>,
    now: AtomicI64,
    fail_batches: AtomicUsize,
    intercept_calls: AtomicUsize,
    emitted: Mutex<Vec<(String, Value)>>,
    interceptor: Option<InterceptFn>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            kv: Mutex::new(BTreeMap::new()),
            now: AtomicI64::new(1_700_000_000_000),
            fail_batches: AtomicUsize::new(0),
            intercept_calls: AtomicUsize::new(0),
            emitted: Mutex::new(Vec::new()),
            interceptor: None,
        }
    }
}

impl FakeHost {
    fn set_now(&self, ts: i64) {
        self.now.store(ts, Ordering::SeqCst);
    }

    fn kv_get(&self, input: Value) -> Result<Value, HostError> {
        let req: KvGetReq = decode(input)?;
        let guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let (value, version) = match guard.get(&(req.namespace, req.key)) {
            Some((v, ver)) => (Some(v.clone()), *ver),
            None => (None, 0),
        };
        encode(&KvGetRes { value, version })
    }

    fn consume_fail_batch(&self) -> bool {
        let mut current = self.fail_batches.load(Ordering::SeqCst);
        while let Some(next) = current.checked_sub(1) {
            match self.fail_batches.compare_exchange(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
        false
    }

    fn kv_batch(&self, input: Value) -> Result<Value, HostError> {
        let req: KvBatchReq = decode(input)?;
        if self.consume_fail_batch() {
            return encode(&KvBatchRes {
                applied: false,
                versions: Vec::new(),
                conflicts: vec![KvConflict {
                    namespace: "dyna_resp_sess".to_owned(),
                    key: "injected".to_owned(),
                    expected_version: 0,
                    actual_version: 1,
                }],
            });
        }
        let mut guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = guard.clone();
        let mut versions = Vec::with_capacity(req.ops.len());
        let mut conflicts = Vec::new();
        for op in req.ops {
            apply_op(&mut next, op, &mut versions, &mut conflicts);
        }
        if !conflicts.is_empty() {
            return encode(&KvBatchRes {
                applied: false,
                versions: Vec::new(),
                conflicts,
            });
        }
        *guard = next;
        encode(&KvBatchRes {
            applied: true,
            versions,
            conflicts: Vec::new(),
        })
    }
}

impl Host for FakeHost {
    fn call<'a>(
        &'a self,
        service: &'a str,
        method: &'a str,
        input: Value,
    ) -> HostFuture<'a, Result<Value, HostError>> {
        let res = match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_batch") => self.kv_batch(input),
            _ => Err(HostError::new("service_not_found", format!("{service}.{method}"))),
        };
        Box::pin(async move { res })
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Option<Value>, HostError>> {
        self.intercept_calls.fetch_add(1, Ordering::SeqCst);
        let res = match &self.interceptor {
            Some(hook) => hook(topic, data),
            None => Some(data),
        };
        Box::pin(async move { Ok(res) })
    }

    fn emit<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<(), HostError>> {
        self.emitted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((topic.to_owned(), data));
        Box::pin(async { Ok(()) })
    }

    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

fn apply_op(
    store: &mut BTreeMap<(String, String), (Value, u64)>,
    op: KvBatchOp,
    versions: &mut Vec<u64>,
    conflicts: &mut Vec<KvConflict>,
) {
    let (ns, key, expected, value) = match op {
        KvBatchOp::Put {
            namespace,
            key,
            value,
            expected_version,
        } => (namespace, key, expected_version, Some(value)),
        KvBatchOp::Delete {
            namespace,
            key,
            expected_version,
        } => (namespace, key, expected_version, None),
    };
    let cur = store.get(&(ns.clone(), key.clone())).map_or(0, |(_, v)| *v);
    if let Some(exp) = expected
        && exp != cur
    {
        conflicts.push(KvConflict {
            namespace: ns,
            key,
            expected_version: exp,
            actual_version: cur,
        });
        return;
    }
    match value {
        Some(v) => {
            store.insert((ns, key), (v, cur + 1));
            versions.push(cur + 1);
        }
        None => {
            store.remove(&(ns, key));
            versions.push(0);
        }
    }
}

fn call_op(
    host: &FakeHost,
    caller: Option<&str>,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    block_on(api::dispatch(host, caller, SERVICE, method, input))
}

fn call_typed<T: serde::de::DeserializeOwned>(
    host: &FakeHost,
    caller: Option<&str>,
    method: &str,
    input: Value,
) -> Result<T, HostError> {
    decode(call_op(host, caller, method, input)?)
}

#[test]
fn hold_list_progress_and_release_lifecycle() {
    assert_eq!(
        (ID, VERSION, PROVIDES, REQUIRES),
        ("dyna.responsibilities", "0.1.0", [SERVICE], [services::STORAGE])
    );
    let host = FakeHost::default();
    let created: HoldRes = call_typed(
        &host,
        Some("dyna.goals"),
        "hold",
        json!({"session_id": "s1", "kind": "goal", "id": "g2", "label": "ship", "metadata": {"p": 1}}),
    )
    .unwrap();
    assert_eq!(created.hold.owner_plugin.as_deref(), Some("dyna.goals"));
    assert_eq!(created.hold.created_at_ms, 1_700_000_000_000);

    let _: HoldRes = call_typed(
        &host,
        Some("dyna.rooms"),
        "hold",
        json!({"session_id": "s1", "kind": "child", "id": "c1", "label": "worker"}),
    )
    .unwrap();
    let listed: ListRes = call_typed(&host, None, "list", json!({"session_id": "s1"})).unwrap();
    assert_eq!(listed.holds.len(), 2);
    assert_eq!((listed.holds[0].kind.as_str(), listed.holds[1].kind.as_str()), ("child", "goal"));

    let filtered: ListRes =
        call_typed(&host, None, "list", json!({"session_id": "s1", "kind": "goal"})).unwrap();
    assert_eq!(filtered.holds.len(), 1);

    host.set_now(1_700_000_005_000);
    let prog: ProgressRes = call_typed(
        &host,
        Some("dyna.goals"),
        "progress",
        json!({"session_id": "s1", "kind": "goal", "id": "g2", "label": "shipped"}),
    )
    .unwrap();
    assert!(prog.updated && prog.last_progress_at_ms == 1_700_000_005_000);

    let rel: ReleaseRes = call_typed(
        &host,
        Some("dyna.goals"),
        "release",
        json!({"session_id": "s1", "kind": "goal", "id": "g2"}),
    )
    .unwrap();
    let again: ReleaseRes = call_typed(
        &host,
        Some("dyna.goals"),
        "release",
        json!({"session_id": "s1", "kind": "goal", "id": "g2"}),
    )
    .unwrap();
    assert!(rel.released && !again.released);
}

#[test]
fn caller_id_ownership_is_enforced_on_mutations() {
    let host = FakeHost::default();
    let _ = call_op(
        &host,
        Some("dyna.rooms"),
        "hold",
        json!({"session_id": "s1", "kind": "child", "id": "c1", "label": "worker"}),
    )
    .unwrap();

    for (method, body) in [
        ("hold", json!({"session_id": "s1", "kind": "child", "id": "c1", "label": "hijack"})),
        ("progress", json!({"session_id": "s1", "kind": "child", "id": "c1"})),
        ("release", json!({"session_id": "s1", "kind": "child", "id": "c1"})),
    ] {
        let err = call_op(&host, Some("dyna.other"), method, body.clone()).unwrap_err();
        assert_eq!(err.code, "forbidden");
        let anon_err = call_op(&host, None, method, body).unwrap_err();
        assert_eq!(anon_err.code, "forbidden");
    }
}

#[test]
fn transfer_hands_up_holds_and_emits_transferred_event() {
    let host = FakeHost::default();
    let _ = call_op(
        &host,
        Some("dyna.goals"),
        "hold",
        json!({"session_id": "child", "kind": "goal", "id": "g1", "label": "deliver"}),
    )
    .unwrap();
    host.set_now(1_700_000_010_000);

    let res: TransferRes = decode(
        call_op(
            &host,
            Some("dyna.rooms"),
            "transfer",
            json!({"from_session_id": "child", "to_session_id": "parent"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(res.transferred.len(), 1);
    assert_eq!(res.transferred[0].session_id, "parent");
    assert_eq!(res.transferred[0].created_at_ms, 1_700_000_000_000);
    assert_eq!(res.transferred[0].last_progress_at_ms, 1_700_000_010_000);
    assert_eq!(res.transferred[0].owner_plugin.as_deref(), Some("dyna.goals"));

    let child_list: ListRes =
        decode(call_op(&host, None, "list", json!({"session_id": "child"})).unwrap()).unwrap();
    let parent_list: ListRes =
        decode(call_op(&host, None, "list", json!({"session_id": "parent"})).unwrap()).unwrap();
    assert!(child_list.holds.is_empty());
    assert_eq!(parent_list.holds.len(), 1);

    let emitted = host.emitted.lock().unwrap();
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].0, TOPIC_TRANSFERRED);
    let evt: TransferredEvent = decode(emitted[0].1.clone()).unwrap();
    assert_eq!(evt.holds.len(), 1);
}

#[test]
fn transfer_veto_refuses_with_zero_mutation() {
    let host = FakeHost {
        interceptor: Some(Box::new(|topic, mut data| {
            if topic == TOPIC_TRANSFER {
                data["veto"] = json!(true);
                data["reason"] = json!("goal still blocked on owner");
            }
            Some(data)
        })),
        ..FakeHost::default()
    };
    let _ = call_op(
        &host,
        Some("dyna.goals"),
        "hold",
        json!({"session_id": "child", "kind": "goal", "id": "g1", "label": "deliver"}),
    )
    .unwrap();

    let err = call_op(
        &host,
        Some("dyna.rooms"),
        "transfer",
        json!({"from_session_id": "child", "to_session_id": "parent"}),
    )
    .unwrap_err();
    assert_eq!(err.code, "transfer_refused");
    assert_eq!(err.message, "goal still blocked on owner");

    let child_list: ListRes =
        decode(call_op(&host, None, "list", json!({"session_id": "child"})).unwrap()).unwrap();
    let parent_list: ListRes =
        decode(call_op(&host, None, "list", json!({"session_id": "parent"})).unwrap()).unwrap();
    assert_eq!(child_list.holds.len(), 1);
    assert!(parent_list.holds.is_empty());
    assert!(host.emitted.lock().unwrap().is_empty());
}

#[test]
fn cas_conflict_retries_cleanly_on_hold_and_transfer() {
    let host = FakeHost::default();
    host.fail_batches.store(2, Ordering::SeqCst);
    let created: HoldRes = decode(
        call_op(
            &host,
            Some("dyna.goals"),
            "hold",
            json!({"session_id": "child", "kind": "goal", "id": "g1", "label": "retry"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(created.hold.id, "g1");

    host.fail_batches.store(2, Ordering::SeqCst);
    let transferred: TransferRes = decode(
        call_op(
            &host,
            Some("dyna.rooms"),
            "transfer",
            json!({"from_session_id": "child", "to_session_id": "parent"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(transferred.transferred.len(), 1);
    assert_eq!(host.intercept_calls.load(Ordering::SeqCst), 3);
}

#[test]
fn untrusted_none_caller_rejected_for_hold_release_progress() {
    let host = FakeHost::default();
    let hold_err = call_op(
        &host,
        None,
        "hold",
        json!({"session_id": "s1", "kind": "goal", "id": "g1", "label": "untrusted"}),
    )
    .unwrap_err();
    assert_eq!(hold_err.code, "forbidden");

    let _: HoldRes = call_typed(
        &host,
        Some("dyna.goals"),
        "hold",
        json!({"session_id": "s1", "kind": "goal", "id": "g1", "label": "owned"}),
    )
    .unwrap();

    let prog_err = call_op(
        &host,
        None,
        "progress",
        json!({"session_id": "s1", "kind": "goal", "id": "g1"}),
    )
    .unwrap_err();
    assert_eq!(prog_err.code, "forbidden");

    let rel_err = call_op(
        &host,
        None,
        "release",
        json!({"session_id": "s1", "kind": "goal", "id": "g1"}),
    )
    .unwrap_err();
    assert_eq!(rel_err.code, "forbidden");

    let listed: ListRes = call_typed(&host, None, "list", json!({"session_id": "s1"})).unwrap();
    assert_eq!(listed.holds.len(), 1);
    let moved: TransferRes = call_typed(
        &host,
        None,
        "transfer",
        json!({"from_session_id": "s1", "to_session_id": "s2"}),
    )
    .unwrap();
    assert_eq!(moved.transferred.len(), 1);
}
