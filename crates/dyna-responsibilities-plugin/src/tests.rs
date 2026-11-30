use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Gate, Host, HostError, HostFuture, block_on, decode, encode};
use crate::manifest::{
    ID, PROVIDES, REQUIRES, SERVICE, TOPIC_TRANSFER, TOPIC_TRANSFERRED, VERSION,
};
use crate::models::{
    HoldRes, HolderOfRes, ListRes, ProgressRes, ReleaseRes, TransferRes, TransferredEvent,
};

type InterceptFn = Box<dyn Fn(&str, Value) -> Option<Value> + Send + Sync>;

struct FakeHost {
    kv: Mutex<BTreeMap<(String, String), Value>>,
    now: AtomicI64,
    put_budget: AtomicUsize,
    emitted: Mutex<Vec<(String, Value)>>,
    interceptor: Option<InterceptFn>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self {
            kv: Mutex::new(BTreeMap::new()),
            now: AtomicI64::new(1_700_000_000_000),
            put_budget: AtomicUsize::new(usize::MAX),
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
        let value = guard.get(&(req.namespace, req.key)).cloned();
        encode(&KvGetRes { value, version: 0 })
    }

    fn kv_put(&self, input: Value) -> Result<Value, HostError> {
        let req: KvPutReq = decode(input)?;
        let left = self.put_budget.load(Ordering::SeqCst);
        if left == 0 {
            return Err(HostError::new("storage_down", "put refused"));
        }
        self.put_budget.store(left - 1, Ordering::SeqCst);
        let mut guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert((req.namespace, req.key), req.value);
        Ok(Value::Null)
    }

    fn kv_delete(&self, input: Value) -> Result<Value, HostError> {
        let req: KvDeleteReq = decode(input)?;
        let mut guard = self.kv.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(req.namespace, req.key));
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
        let res = match (service, method) {
            (services::STORAGE, "kv_get") => self.kv_get(input),
            (services::STORAGE, "kv_put") => self.kv_put(input),
            (services::STORAGE, "kv_delete") => self.kv_delete(input),
            (services::STORAGE, "kv_list") => self.kv_list(input),
            _ => Err(HostError::new("service_not_found", format!("{service}.{method}"))),
        };
        Box::pin(async move { res })
    }

    fn emit_intercept<'a>(
        &'a self,
        topic: &'a str,
        data: Value,
    ) -> HostFuture<'a, Result<Option<Value>, HostError>> {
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

fn call_op(
    host: &FakeHost,
    caller: Option<&str>,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    let meta = api::CallMeta {
        caller,
        service: SERVICE,
        method,
    };
    block_on(api::dispatch(host, &Gate::default(), meta, input))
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
    assert_eq!(created.hold.owner_plugin.as_str(), "dyna.goals");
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
    assert_eq!(res.transferred[0].owner_plugin.as_str(), "dyna.goals");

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
fn a_hold_is_unique_across_sessions_and_the_old_session_can_no_longer_release_it() {
    let host = FakeHost::default();
    let _: HoldRes = call_typed(
        &host,
        Some("dyna.goals"),
        "hold",
        json!({"session_id": "old", "kind": "goal", "id": "r:g1", "label": "a"}),
    )
    .unwrap();
    let held: HolderOfRes =
        call_typed(&host, None, "holder_of", json!({"kind": "goal", "id": "r:g1"})).unwrap();
    assert_eq!(held.hold.unwrap().session_id, "old");

    let _: HoldRes = call_typed(
        &host,
        Some("dyna.goals"),
        "hold",
        json!({"session_id": "new", "kind": "goal", "id": "r:g1", "label": "a"}),
    )
    .unwrap();
    let stale: ReleaseRes = call_typed(
        &host,
        Some("dyna.goals"),
        "release",
        json!({"session_id": "old", "kind": "goal", "id": "r:g1"}),
    )
    .unwrap();
    assert!(!stale.released);
    let old: ListRes = call_typed(&host, None, "list", json!({"session_id": "old"})).unwrap();
    let new: ListRes = call_typed(&host, None, "list", json!({"session_id": "new"})).unwrap();
    assert!(old.holds.is_empty());
    assert_eq!(new.holds.len(), 1);
    let missing: HolderOfRes =
        call_typed(&host, None, "holder_of", json!({"kind": "goal", "id": "nope"})).unwrap();
    assert!(missing.hold.is_none());
}

#[test]
fn kind_with_a_colon_is_rejected() {
    let host = FakeHost::default();
    let err = call_op(
        &host,
        Some("dyna.goals"),
        "hold",
        json!({"session_id": "s1", "kind": "a:b", "id": "g1"}),
    )
    .unwrap_err();
    assert_eq!(err.code, "invalid_args");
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

#[test]
fn undecodable_hold_record_is_skipped_by_list() {
    let host = FakeHost::default();
    let _: HoldRes = call_typed(
        &host,
        Some("dyna.goals"),
        "hold",
        json!({"session_id": "s1", "kind": "goal", "id": "g1", "label": "ok"}),
    )
    .unwrap();
    let bad_key = ("dyna_resp_holds".to_owned(), "hold:goal:bad".to_owned());
    host.kv.lock().unwrap().insert(bad_key, json!("garbage"));
    let listed: ListRes = call_typed(&host, None, "list", json!({"session_id": "s1"})).unwrap();
    assert_eq!(listed.holds.len(), 1);
    assert_eq!(listed.holds[0].id, "g1");
}

#[test]
fn transfer_that_fails_midway_still_emits_for_the_holds_already_moved() {
    let host = FakeHost::default();
    for id in ["g1", "g2"] {
        let _: HoldRes = call_typed(
            &host,
            Some("dyna.goals"),
            "hold",
            json!({"session_id": "child", "kind": "goal", "id": id, "label": "x"}),
        )
        .unwrap();
    }
    host.put_budget.store(1, Ordering::SeqCst);
    let err = call_op(
        &host,
        Some("dyna.rooms"),
        "transfer",
        json!({"from_session_id": "child", "to_session_id": "parent"}),
    )
    .unwrap_err();
    assert_eq!(err.code, "storage_down");
    let emitted = host.emitted.lock().unwrap();
    assert_eq!(emitted.len(), 1);
    let evt: TransferredEvent = decode(emitted[0].1.clone()).unwrap();
    assert_eq!(evt.holds.len(), 1);
    assert_eq!(evt.holds[0].id, "g1");
}
