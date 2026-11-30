use std::collections::{BTreeMap, BTreeSet};

use dyna_caller::CallerPolicy;
use dyna_room::types::Principal;
use serde_json::{Value, json};

use crate::domain::{
    check_delivery_target, check_scope_authority, compute_coalesced_delay_ms,
    compute_missed_catchup, format_digest_notice, format_due_notice, format_event_notice,
    format_manual_fire_notice, prune_and_check_rate, validate_feed_input, validate_fire_payload,
    validate_state_value, validate_subscription_shape,
};
use crate::host::{Host, HostError, decode, encode};
use crate::integrations::{
    call_deliver_event, call_deliver_lifecycle, cancel_next_timer, emit_fired, is_room_paused,
    load_room_tree, post_notice, register_link_allowlist, schedule_next_timer,
};
use crate::manifest::{
    ID, PAUSED_BACKOFF_MS, SERVICE, TOPIC_LINK_READY, TOPIC_SESSION_CLOSED, TOPIC_TICK,
};
use crate::models::{
    AddReq, AddRes, DeliverEventReq, DeliverEventRes, DigestBuffer, DigestEntry, EventFields,
    FeedDedupRecord, FireReq, FireRes, IngestFeedReq, IngestFeedRes, LinkEnvelope, ListReq,
    ListRes, RemoveReq, RemoveRes, SessionClosedEvent, SetEnabledReq, SetEnabledRes, StateReq,
    StateRes, SubStatus, SubscriptionRecord, SubscriptionScope, TickReq, TickRes, UpdateReq,
    UpdateRes,
};
use crate::store::{
    self, MAX_CAS_ATTEMPTS, NS_DIGEST, NS_FEED_DEDUP, NS_FEED_RATE, NS_STATE, NS_SUB_INDEX,
    NS_SUBS, cas_exhausted, commit_batch, dedup_key, delete_op, digest_key, index_key,
    is_cas_conflict, put_op, rate_key, state_key, sub_key,
};
use crate::where_filter::{matches_where, parse_clauses};

const OWNER_PLUGINS: &[&str] = &["dyna.owner", "dyna.ui", ID];
const CRUD_CALLERS: &[&str] = &["dyna.owner", "dyna.ui", "dyna.rooms", "dyna.workflows", ID];
const INGEST_CALLERS: &[&str] = &["dyna.owner", "dyna.ui", "dyna.rooms", ID];
const LIST_CALLERS: &[&str] = &[
    "dyna.owner",
    "dyna.ui",
    "dyna.rooms",
    "dyna.context",
    "dyna.workflows",
    ID,
];
const EVENT_CALLERS: &[&str] = &[
    "dyna.owner",
    "dyna.ui",
    "dyna.rooms",
    "dyna.github",
    "dyna.ops",
    ID,
];
const TICK_CALLERS: &[&str] = &["dyna.owner", "dyna.ui", ID];

pub(crate) struct CallMeta<'a> {
    pub caller: Option<&'a str>,
    pub service: &'a str,
    pub method: &'a str,
}

pub fn caller_policy() -> CallerPolicy {
    CallerPolicy::new()
        .allow_methods(
            &["add", "update", "fire", "set_enabled", "state", "remove"],
            CRUD_CALLERS,
        )
        .allow("ingest_feed", INGEST_CALLERS)
        .allow("list", LIST_CALLERS)
        .allow("deliver_event", EVENT_CALLERS)
        .allow("tick", TICK_CALLERS)
        .allow("link_subscription", &["dyna.link"])
}

fn check_caller(caller: Option<&str>, method: &str) -> Result<(), HostError> {
    caller_policy()
        .check(caller, method)
        .map_err(|err| HostError::new("forbidden", err.to_string()))
}

fn resolve_principal(
    caller: Option<&str>,
    actor_session: Option<&str>,
) -> Result<Principal, HostError> {
    if let Some(session) = actor_session.filter(|s| !s.is_empty()) {
        return Ok(Principal::session(session.to_owned()));
    }
    if caller.is_some_and(|c| OWNER_PLUGINS.contains(&c)) {
        return Ok(Principal::Owner);
    }
    Err(HostError::new(
        "forbidden",
        "actor_session is required for non-owner callers",
    ))
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    meta: CallMeta<'_>,
    input: Value,
) -> Result<Value, HostError> {
    if meta.service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {}.{}", meta.service, meta.method),
        ));
    }
    check_caller(meta.caller, meta.method)?;
    if meta.method == "link_subscription" {
        return handle_link(host, decode(input)?).await;
    }
    dispatch_method(host, meta.caller, meta.method, input).await
}

async fn dispatch_method<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match method {
        "add" => encode(&handle_add(host, caller, decode(input)?).await?),
        "update" => encode(&handle_update(host, caller, decode(input)?).await?),
        "fire" => encode(&handle_fire(host, caller, decode(input)?).await?),
        "set_enabled" => encode(&handle_set_enabled(host, caller, decode(input)?).await?),
        "state" => encode(&handle_state(host, caller, decode(input)?).await?),
        "list" => encode(&handle_list(host, caller, decode(input)?).await?),
        "remove" => encode(&handle_remove(host, caller, decode(input)?).await?),
        "ingest_feed" => encode(&handle_ingest_feed(host, caller, decode(input)?).await?),
        "deliver_event" => encode(&handle_deliver_event(host, decode(input)?).await?),
        "tick" => {
            let req: TickReq = if input.is_null() {
                TickReq::default()
            } else {
                decode(input)?
            };
            let now = req.now_ms.unwrap_or_else(|| host.now_ms());
            encode(&reconcile_due(host, now).await?)
        }
        _ => Err(HostError::new(
            "unknown_method",
            format!("unsupported method {method}"),
        )),
    }
}

async fn handle_link<H: Host + ?Sized>(host: &H, env: LinkEnvelope) -> Result<Value, HostError> {
    let mut obj = match env.payload {
        Value::Object(map) => map,
        _ => {
            return Err(HostError::new(
                "invalid_argument",
                "link_subscription payload must be a JSON object",
            ));
        }
    };
    let action = obj
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| HostError::new("invalid_argument", "missing 'action' in link payload"))?
        .to_owned();
    if obj
        .get("deliver_service")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return Err(HostError::new(
            "forbidden",
            "deliver_service is not allowed via link_subscription",
        ));
    }
    obj.insert("room_id".to_owned(), Value::String(env.room_id));
    obj.insert("actor_session".to_owned(), Value::String(env.session_id));
    let payload = Value::Object(obj);
    match action.as_str() {
        "add" | "update" | "fire" | "set_enabled" | "state" | "list" | "remove" => {
            dispatch_method(host, Some("dyna.rooms"), &action, payload).await
        }
        other => Err(HostError::new(
            "invalid_argument",
            format!("unsupported link_subscription action '{other}'"),
        )),
    }
}

async fn handle_add<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    mut req: AddReq,
) -> Result<AddRes, HostError> {
    req.wake = req.wake.trim().to_owned();
    req.deliver_service = req
        .deliver_service
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let every_ms = validate_subscription_shape(&req.on, &req.every, &req.where_clauses)?;
    let snapshot = load_room_tree(host, &req.room_id).await?;
    authorize_add(caller, &mut req, snapshot.as_ref())?;
    let deliver_owner = if req.deliver_service.is_some() {
        caller.unwrap_or_default().to_owned()
    } else {
        String::new()
    };
    let now = host.now_ms();
    let record = commit_new_sub(host, &req, &deliver_owner, every_ms, now).await?;
    if record.every_ms > 0 {
        rearm_timer(host, now).await;
    }
    Ok(AddRes {
        subscription: record.to_info(0),
    })
}

fn authorize_add(
    caller: Option<&str>,
    req: &mut AddReq,
    snapshot: Option<&crate::domain::RoomTreeSnapshot>,
) -> Result<(), HostError> {
    let has_actor = req
        .actor_session
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let is_owner_plugin = caller.is_some_and(|c| OWNER_PLUGINS.contains(&c));
    if !has_actor && !is_owner_plugin {
        if req.scope != SubscriptionScope::Room
            || req.room_id.trim().is_empty()
            || !req.session_id.trim().is_empty()
            || req.is_default
            || req.deliver_service.is_none()
            || !req.wake.is_empty()
        {
            return Err(HostError::new(
                "forbidden",
                "non-owner plugin without actor_session may only add room-scoped deliver_service subscriptions",
            ));
        }
        return Ok(());
    }
    let principal = resolve_principal(caller, req.actor_session.as_deref())?;
    if !matches!(principal, Principal::Owner) {
        req.is_default = false;
    }
    check_scope_authority(&principal, req.scope, &req.room_id, &req.session_id, snapshot)?;
    check_delivery_target(&principal, &req.wake, req.deliver_service.as_deref(), snapshot)
}

async fn commit_new_sub<H: Host + ?Sized>(
    host: &H,
    req: &AddReq,
    deliver_owner: &str,
    every_ms: i64,
    now_ms: i64,
) -> Result<SubscriptionRecord, HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut idx = store::get_index(host).await?;
        idx.value.next_seq = idx.value.next_seq.saturating_add(1);
        let id = format!("sub_{}", idx.value.next_seq);
        idx.value.ids.push(id.clone());
        let record = build_sub_record(id.clone(), req, deliver_owner, every_ms, now_ms);
        let ops = vec![
            put_op(NS_SUBS, sub_key(&id), &record, Some(0))?,
            put_op(NS_SUB_INDEX, index_key(), &idx.value, Some(idx.version))?,
        ];
        match commit_batch(host, ops).await {
            Ok(_) => return Ok(record),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("add"))
}

fn build_sub_record(
    id: String,
    req: &AddReq,
    deliver_owner: &str,
    every_ms: i64,
    now_ms: i64,
) -> SubscriptionRecord {
    let due_at_ms = if every_ms > 0 {
        now_ms.saturating_add(every_ms)
    } else {
        0
    };
    SubscriptionRecord {
        id,
        scope: req.scope,
        room_id: req.room_id.clone(),
        session_id: req.session_id.clone(),
        on: req.on.clone(),
        every: req.every.clone(),
        every_ms,
        where_clauses: req.where_clauses.clone(),
        wake: req.wake.clone(),
        deliver_service: req.deliver_service.clone(),
        deliver_owner: deliver_owner.to_owned(),
        key: req.key.clone(),
        parent: req.parent.clone(),
        latest: req.latest,
        status: SubStatus::Enabled,
        is_default: req.is_default,
        due_at_ms,
        last_at_ms: 0,
        missed_fires: 0,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
    }
}

async fn load_authorized_sub<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    actor_session: Option<&str>,
    id: &str,
) -> Result<(store::Versioned<SubscriptionRecord>, Principal), HostError> {
    let sub_v = store::get_sub(host, id)
        .await?
        .ok_or_else(|| HostError::new("not_found", format!("subscription '{id}' not found")))?;
    let has_actor = actor_session.is_some_and(|s| !s.trim().is_empty());
    let is_owner_plugin = caller.is_some_and(|c| OWNER_PLUGINS.contains(&c));
    if !has_actor && !is_owner_plugin {
        if let Some(c) = caller
            && !sub_v.value.deliver_owner.is_empty()
            && sub_v.value.deliver_owner == c
        {
            return Ok((sub_v, Principal::Service { name: c.to_owned() }));
        }
        return Err(HostError::new(
            "forbidden",
            "actor_session is required for non-owner callers",
        ));
    }
    let principal = resolve_principal(caller, actor_session)?;
    let snapshot = load_room_tree(host, &sub_v.value.room_id).await?;
    check_scope_authority(
        &principal,
        sub_v.value.scope,
        &sub_v.value.room_id,
        &sub_v.value.session_id,
        snapshot.as_ref(),
    )?;
    Ok((sub_v, principal))
}

async fn handle_update<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    req: UpdateReq,
) -> Result<UpdateRes, HostError> {
    let now = host.now_ms();
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut sub_v, principal) =
            load_authorized_sub(host, caller, req.actor_session.as_deref(), &req.id).await?;
        let prev_sub = sub_v.value.clone();
        let every_changed =
            apply_update_fields(&mut sub_v.value, &req, (&principal, caller), host).await?;
        if every_changed {
            sub_v.value.due_at_ms = if sub_v.value.every_ms > 0 && sub_v.value.is_enabled() {
                now.saturating_add(sub_v.value.every_ms)
            } else {
                0
            };
        }
        sub_v.value.updated_at_ms = now;
        let ops = vec![put_op(
            NS_SUBS,
            sub_key(&req.id),
            &sub_v.value,
            Some(sub_v.version),
        )?];
        match commit_batch(host, ops).await {
            Ok(_) => {
                if every_changed {
                    rearm_timer(host, now).await;
                }
                if prev_sub.deliver_service != sub_v.value.deliver_service {
                    call_deliver_lifecycle(host, &prev_sub, "remove").await;
                }
                call_deliver_lifecycle(host, &sub_v.value, "update").await;
                let waiting = store::get_digest(host, &req.id).await?.value.entries.len();
                return Ok(UpdateRes {
                    subscription: sub_v.value.to_info(waiting),
                });
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("update"))
}

async fn apply_update_fields<H: Host + ?Sized>(
    sub: &mut SubscriptionRecord,
    req: &UpdateReq,
    auth: (&Principal, Option<&str>),
    host: &H,
) -> Result<bool, HostError> {
    let (principal, caller) = auth;
    if let Some(on) = &req.on {
        sub.on = on.clone();
    }
    let every_changed = if let Some(every) = &req.every {
        let changed = sub.every != *every;
        sub.every = every.clone();
        changed
    } else {
        false
    };
    if let Some(clauses) = &req.where_clauses {
        sub.where_clauses = clauses.clone();
    }
    if let Some(wake) = &req.wake {
        sub.wake = wake.trim().to_owned();
    }
    if let Some(svc) = &req.deliver_service {
        apply_deliver_service_update(sub, svc, caller);
    }
    if req.wake.is_some() || req.deliver_service.is_some() {
        let snapshot = load_room_tree(host, &sub.room_id).await?;
        check_delivery_target(
            principal,
            &sub.wake,
            sub.deliver_service.as_deref(),
            snapshot.as_ref(),
        )?;
    }
    if let Some(key) = &req.key {
        sub.key = key.clone();
    }
    if let Some(latest) = req.latest {
        sub.latest = latest;
    }
    if let Some(parent) = &req.parent {
        sub.parent = parent.clone();
    }
    sub.every_ms = validate_subscription_shape(&sub.on, &sub.every, &sub.where_clauses)?;
    Ok(every_changed)
}

fn apply_deliver_service_update(sub: &mut SubscriptionRecord, svc: &str, caller: Option<&str>) {
    let trimmed = svc.trim();
    if trimmed.is_empty() {
        sub.deliver_service = None;
        sub.deliver_owner.clear();
        return;
    }
    if sub.deliver_service.as_deref() != Some(trimmed) || sub.deliver_owner.is_empty() {
        sub.deliver_owner = caller.unwrap_or_default().to_owned();
    }
    sub.deliver_service = Some(trimmed.to_owned());
}

async fn handle_set_enabled<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    req: SetEnabledReq,
) -> Result<SetEnabledRes, HostError> {
    let now = host.now_ms();
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut sub_v, _) =
            load_authorized_sub(host, caller, req.actor_session.as_deref(), &req.id).await?;
        sub_v.value.status = if req.enabled {
            SubStatus::Enabled
        } else {
            SubStatus::Disabled
        };
        sub_v.value.due_at_ms = if req.enabled && sub_v.value.every_ms > 0 {
            now.saturating_add(sub_v.value.every_ms)
        } else {
            0
        };
        sub_v.value.updated_at_ms = now;
        let ops = vec![put_op(
            NS_SUBS,
            sub_key(&req.id),
            &sub_v.value,
            Some(sub_v.version),
        )?];
        match commit_batch(host, ops).await {
            Ok(_) => {
                rearm_timer(host, now).await;
                call_deliver_lifecycle(host, &sub_v.value, "set_enabled").await;
                let waiting = store::get_digest(host, &req.id).await?.value.entries.len();
                return Ok(SetEnabledRes {
                    subscription: sub_v.value.to_info(waiting),
                });
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("set_enabled"))
}

async fn handle_fire<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    req: FireReq,
) -> Result<FireRes, HostError> {
    let (kind, payload) = validate_fire_payload(req.event.as_ref(), req.data.as_ref())?;
    let (sub_v, _) =
        load_authorized_sub(host, caller, req.actor_session.as_deref(), &req.id).await?;
    let now = host.now_ms();
    let _ = bump_last_fired(host, &req.id, now).await;
    if sub_v.value.deliver_service.is_some() {
        let ev = json!({ "type": kind, "payload": payload });
        call_deliver_event(host, &sub_v.value, &sub_v.value.room_id, ev).await;
    } else {
        let notice = format_manual_fire_notice(&sub_v.value.id, kind, payload.as_ref());
        post_notice(host, &sub_v.value.room_id, Some(&sub_v.value.wake), &notice).await;
    }
    emit_fired(
        host,
        json!({
            "subscription_id": sub_v.value.id,
            "room_id": sub_v.value.room_id,
            "wake": sub_v.value.wake,
            "deliver_service": sub_v.value.deliver_service,
            "kind": kind,
            "late_by_ms": 0,
            "missed_slots": 0
        }),
    )
    .await;
    Ok(FireRes {
        subscription_id: sub_v.value.id,
        kind: kind.to_owned(),
        wake: sub_v.value.wake,
        fired_at_ms: now,
    })
}

async fn handle_state<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    req: StateReq,
) -> Result<StateRes, HostError> {
    let _ = load_authorized_sub(host, caller, req.actor_session.as_deref(), &req.id).await?;
    let Some(key) = req.key.filter(|k| !k.is_empty()) else {
        if req.value.is_some() {
            return Err(HostError::new(
                "invalid_argument",
                "key is required when writing state",
            ));
        }
        let state = store::get_state(host, &req.id).await?.value;
        return Ok(StateRes {
            values: Some(state.values),
            key: None,
            value: None,
        });
    };
    let Some(write_opt) = req.value else {
        let state = store::get_state(host, &req.id).await?.value;
        return Ok(StateRes {
            values: None,
            key: Some(key.clone()),
            value: state.values.get(&key).cloned(),
        });
    };
    if let Some(val) = &write_opt {
        validate_state_value(val)?;
    }
    write_state_key(host, &req.id, key, write_opt).await
}

async fn write_state_key<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    key: String,
    write_opt: Option<Value>,
) -> Result<StateRes, HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut state_v = store::get_state(host, sub_id).await?;
        match &write_opt {
            Some(val) => {
                state_v.value.values.insert(key.clone(), val.clone());
            }
            None => {
                state_v.value.values.remove(&key);
            }
        }
        let ops = vec![put_op(
            NS_STATE,
            state_key(sub_id),
            &state_v.value,
            Some(state_v.version),
        )?];
        match commit_batch(host, ops).await {
            Ok(_) => {
                return Ok(StateRes {
                    values: None,
                    key: Some(key),
                    value: write_opt,
                });
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("state"))
}

async fn handle_list<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    req: ListReq,
) -> Result<ListRes, HostError> {
    if req.room_id.is_empty() {
        let principal = resolve_principal(caller, req.actor_session.as_deref())?;
        if !matches!(principal, Principal::Owner) {
            return Err(HostError::new(
                "forbidden",
                "listing machine subscriptions requires owner",
            ));
        }
    }
    let idx = store::get_index(host).await?.value;
    let mut subscriptions = Vec::new();
    for id in idx.ids {
        let Some(sub) = store::get_sub(host, &id).await?.map(|v| v.value) else {
            continue;
        };
        if !matches_list_filter(&sub, &req) {
            continue;
        }
        let waiting = if !sub.on.is_empty() && sub.every_ms > 0 {
            store::get_digest(host, &sub.id).await?.value.entries.len()
        } else {
            0
        };
        subscriptions.push(sub.to_info(waiting));
    }
    Ok(ListRes { subscriptions })
}

fn matches_list_filter(sub: &SubscriptionRecord, req: &ListReq) -> bool {
    if req.room_id.is_empty() {
        if sub.scope != SubscriptionScope::Machine {
            return false;
        }
    } else if sub.room_id != req.room_id {
        return false;
    }
    if let Some(scope) = req.scope
        && sub.scope != scope
    {
        return false;
    }
    if let Some(sess) = req.session_id.as_deref().filter(|s| !s.is_empty())
        && sub.session_id != sess
    {
        return false;
    }
    true
}

async fn handle_remove<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    req: RemoveReq,
) -> Result<RemoveRes, HostError> {
    let (sub_v, _) =
        load_authorized_sub(host, caller, req.actor_session.as_deref(), &req.id).await?;
    if sub_v.value.is_default {
        return Err(HostError::new(
            "forbidden",
            "default subscriptions cannot be removed",
        ));
    }
    delete_subscription(host, &req.id).await?;
    call_deliver_lifecycle(host, &sub_v.value, "remove").await;
    rearm_timer(host, host.now_ms()).await;
    Ok(RemoveRes {
        id: req.id,
        removed: true,
    })
}

async fn delete_subscription<H: Host + ?Sized>(host: &H, id: &str) -> Result<(), HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let Some(sub_v) = store::get_sub(host, id).await? else {
            return Ok(());
        };
        let mut idx = store::get_index(host).await?;
        idx.value.ids.retain(|item| item != id);
        let ops = vec![
            delete_op(NS_SUBS, sub_key(id), Some(sub_v.version)),
            delete_op(NS_STATE, state_key(id), None),
            delete_op(NS_DIGEST, digest_key(id), None),
            put_op(NS_SUB_INDEX, index_key(), &idx.value, Some(idx.version))?,
        ];
        match commit_batch(host, ops).await {
            Ok(_) => return Ok(()),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("remove"))
}

async fn handle_ingest_feed<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    req: IngestFeedReq,
) -> Result<IngestFeedRes, HostError> {
    let _ = resolve_principal(caller, req.actor_session.as_deref())?;
    validate_feed_input(&req)?;
    let now = host.now_ms();
    if store::get_feed_dedup(host, &req.room_id, &req.service, &req.msg_id)
        .await?
        .is_some()
    {
        return Ok(IngestFeedRes {
            duplicate: true,
            matched: 0,
            fired: 0,
            buffered: 0,
        });
    }
    if !record_feed_dedup_and_rate(host, &req, now).await? {
        return Ok(IngestFeedRes {
            duplicate: true,
            matched: 0,
            fired: 0,
            buffered: 0,
        });
    }
    let event_req = DeliverEventReq {
        room_id: req.room_id.clone(),
        event_type: "service.message".to_owned(),
        fields: vec![EventFields {
            service: req.service.clone(),
            author: req.author.clone(),
            text: req.text.clone(),
            ..Default::default()
        }],
        summary: format!("[{}] {}: {}", req.service, req.author, req.text),
        payload: json!({
            "service": req.service,
            "msg_id": req.msg_id,
            "author": req.author,
            "text": req.text,
            "data": req.data
        }),
    };
    let delivered = handle_deliver_event(host, event_req).await?;
    Ok(IngestFeedRes {
        duplicate: false,
        matched: delivered.matched,
        fired: delivered.fired,
        buffered: delivered.buffered,
    })
}

async fn record_feed_dedup_and_rate<H: Host + ?Sized>(
    host: &H,
    req: &IngestFeedReq,
    now_ms: i64,
) -> Result<bool, HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        if store::get_feed_dedup(host, &req.room_id, &req.service, &req.msg_id)
            .await?
            .is_some()
        {
            return Ok(false);
        }
        let mut rate_v = store::get_feed_rate(host, &req.room_id, &req.service).await?;
        prune_and_check_rate(&mut rate_v.value.timestamps_ms, now_ms)?;
        let dedup = FeedDedupRecord { seen_at_ms: now_ms };
        let ops = vec![
            put_op(
                NS_FEED_DEDUP,
                dedup_key(&req.room_id, &req.service, &req.msg_id),
                &dedup,
                Some(0),
            )?,
            put_op(
                NS_FEED_RATE,
                rate_key(&req.room_id, &req.service),
                &rate_v.value,
                Some(rate_v.version),
            )?,
        ];
        match commit_batch(host, ops).await {
            Ok(_) => return Ok(true),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("ingest_feed"))
}

async fn handle_deliver_event<H: Host + ?Sized>(
    host: &H,
    req: DeliverEventReq,
) -> Result<DeliverEventRes, HostError> {
    let idx = store::get_index(host).await?.value;
    let now = host.now_ms();
    let mut matched = 0usize;
    let mut fired = 0usize;
    let mut buffered = 0usize;
    for id in idx.ids {
        let Some(sub) = store::get_sub(host, &id).await?.map(|v| v.value) else {
            continue;
        };
        if !sub_matches_event(&sub, &req)? {
            continue;
        }
        matched += 1;
        if sub.every_ms > 0 {
            append_digest_entry(host, &sub.id, &req, now).await?;
            buffered += 1;
        } else {
            deliver_immediate_event(host, &sub, &req, now).await;
            fired += 1;
        }
    }
    Ok(DeliverEventRes {
        matched,
        fired,
        buffered,
    })
}

fn sub_matches_event(sub: &SubscriptionRecord, req: &DeliverEventReq) -> Result<bool, HostError> {
    if !sub.is_enabled() {
        return Ok(false);
    }
    if sub.scope != SubscriptionScope::Machine && sub.room_id != req.room_id {
        return Ok(false);
    }
    if !sub.on.iter().any(|ev| ev == &req.event_type) {
        return Ok(false);
    }
    let clauses = parse_clauses(&sub.where_clauses)?;
    Ok(matches_where(&clauses, &req.fields))
}

async fn append_digest_entry<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    req: &DeliverEventReq,
    now_ms: i64,
) -> Result<(), HostError> {
    let entry = DigestEntry {
        event_type: req.event_type.clone(),
        summary: req.summary.clone(),
        payload: req.payload.clone(),
        received_at_ms: now_ms,
    };
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut buf_v = store::get_digest(host, sub_id).await?;
        buf_v.value.entries.push(entry.clone());
        let ops = vec![put_op(
            NS_DIGEST,
            digest_key(sub_id),
            &buf_v.value,
            Some(buf_v.version),
        )?];
        match commit_batch(host, ops).await {
            Ok(_) => return Ok(()),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("append_digest"))
}

async fn deliver_immediate_event<H: Host + ?Sized>(
    host: &H,
    sub: &SubscriptionRecord,
    req: &DeliverEventReq,
    now_ms: i64,
) {
    let _ = bump_last_fired(host, &sub.id, now_ms).await;
    let target_room = if sub.room_id.is_empty() {
        req.room_id.as_str()
    } else {
        sub.room_id.as_str()
    };
    if sub.deliver_service.is_some() {
        let ev = json!({
            "type": req.event_type,
            "summary": req.summary,
            "payload": req.payload,
        });
        call_deliver_event(host, sub, target_room, ev).await;
    } else {
        let notice = format_event_notice(&sub.id, &req.event_type, &req.summary);
        post_notice(host, target_room, Some(&sub.wake), &notice).await;
    }
    emit_fired(
        host,
        json!({
            "subscription_id": sub.id,
            "room_id": target_room,
            "wake": sub.wake,
            "deliver_service": sub.deliver_service,
            "kind": req.event_type,
            "late_by_ms": 0,
            "missed_slots": 0
        }),
    )
    .await;
}

async fn bump_last_fired<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    now_ms: i64,
) -> Result<(), HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let Some(mut sub_v) = store::get_sub(host, sub_id).await? else {
            return Ok(());
        };
        sub_v.value.last_at_ms = now_ms;
        sub_v.value.updated_at_ms = now_ms;
        let ops = vec![put_op(
            NS_SUBS,
            sub_key(sub_id),
            &sub_v.value,
            Some(sub_v.version),
        )?];
        match commit_batch(host, ops).await {
            Ok(_) => return Ok(()),
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("bump_last_fired"))
}

pub(crate) async fn reconcile_due<H: Host + ?Sized>(
    host: &H,
    now_ms: i64,
) -> Result<TickRes, HostError> {
    let idx = store::get_index(host).await?.value;
    let mut paused_cache: BTreeMap<String, bool> = BTreeMap::new();
    let mut fired = 0usize;
    let mut deferred = 0usize;
    let mut earliest: Option<i64> = None;
    for id in idx.ids {
        let Some(sub) = store::get_sub(host, &id).await?.map(|v| v.value) else {
            continue;
        };
        if !sub.is_enabled() || sub.every_ms <= 0 || sub.due_at_ms <= 0 {
            continue;
        }
        if sub.due_at_ms > now_ms {
            earliest = min_opt(earliest, sub.due_at_ms);
            continue;
        }
        if cached_room_paused(host, &sub.room_id, &mut paused_cache).await? {
            deferred += 1;
            earliest = min_opt(earliest, now_ms.saturating_add(PAUSED_BACKOFF_MS));
            continue;
        }
        if let Some((did_fire, next_due)) = fire_due_subscription(host, &id, now_ms).await? {
            if did_fire {
                fired += 1;
            }
            earliest = min_opt(earliest, next_due);
        }
    }
    let next_delay_ms = arm_or_cancel_timer(host, earliest, now_ms).await;
    Ok(TickRes {
        fired,
        deferred,
        next_delay_ms,
    })
}

async fn fire_due_subscription<H: Host + ?Sized>(
    host: &H,
    sub_id: &str,
    now_ms: i64,
) -> Result<Option<(bool, i64)>, HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let Some(mut sub_v) = store::get_sub(host, sub_id).await? else {
            return Ok(None);
        };
        if !sub_v.value.is_enabled() || sub_v.value.every_ms <= 0 || sub_v.value.due_at_ms <= 0 {
            return Ok(None);
        }
        if sub_v.value.due_at_ms > now_ms {
            return Ok(Some((false, sub_v.value.due_at_ms)));
        }
        let (missed_slots, late_by_ms, next_due) =
            compute_missed_catchup(sub_v.value.due_at_ms, sub_v.value.every_ms, now_ms);
        let (entries, should_notify, ops) =
            prepare_due_commit(host, &mut sub_v, next_due, now_ms, missed_slots).await?;
        match commit_batch(host, ops).await {
            Ok(_) => {
                if should_notify {
                    notify_due_fire(host, &sub_v.value, &entries, late_by_ms, missed_slots).await;
                }
                return Ok(Some((should_notify, next_due)));
            }
            Err(err) if is_cas_conflict(&err) => continue,
            Err(err) => return Err(err),
        }
    }
    Err(cas_exhausted("fire_due_subscription"))
}

async fn prepare_due_commit<H: Host + ?Sized>(
    host: &H,
    sub_v: &mut store::Versioned<SubscriptionRecord>,
    next_due: i64,
    now_ms: i64,
    missed_slots: u64,
) -> Result<(Vec<DigestEntry>, bool, Vec<nacho_contracts::storage::KvBatchOp>), HostError> {
    let sub_id = sub_v.value.id.clone();
    let is_digest = !sub_v.value.on.is_empty();
    let digest_v = if is_digest {
        Some(store::get_digest(host, &sub_id).await?)
    } else {
        None
    };
    let entries = digest_v
        .as_ref()
        .map(|d| d.value.entries.clone())
        .unwrap_or_default();
    let should_notify = !is_digest || !entries.is_empty();
    sub_v.value.due_at_ms = next_due;
    sub_v.value.updated_at_ms = now_ms;
    if should_notify {
        sub_v.value.last_at_ms = now_ms;
        sub_v.value.missed_fires = sub_v
            .value
            .missed_fires
            .saturating_add(missed_slots.saturating_sub(1));
    }
    let mut ops = vec![put_op(
        NS_SUBS,
        sub_key(&sub_id),
        &sub_v.value,
        Some(sub_v.version),
    )?];
    if let Some(dv) = digest_v
        && !entries.is_empty()
    {
        ops.push(put_op(
            NS_DIGEST,
            digest_key(&sub_id),
            &DigestBuffer::default(),
            Some(dv.version),
        )?);
    }
    Ok((entries, should_notify, ops))
}

async fn notify_due_fire<H: Host + ?Sized>(
    host: &H,
    sub: &SubscriptionRecord,
    entries: &[DigestEntry],
    late_by_ms: i64,
    missed_slots: u64,
) {
    let is_digest = !sub.on.is_empty();
    let kind = if is_digest { "hook.digest" } else { "hook.due" };
    if sub.deliver_service.is_some() {
        let ev = if is_digest {
            json!({
                "type": kind,
                "entries": entries,
                "late_by_ms": late_by_ms,
                "missed_slots": missed_slots,
            })
        } else {
            json!({
                "type": kind,
                "every": sub.every,
                "late_by_ms": late_by_ms,
                "missed_slots": missed_slots,
            })
        };
        call_deliver_event(host, sub, &sub.room_id, ev).await;
    } else {
        let text = if is_digest {
            format_digest_notice(&sub.id, entries, late_by_ms, missed_slots)
        } else {
            format_due_notice(&sub.id, &sub.every, late_by_ms, missed_slots)
        };
        post_notice(host, &sub.room_id, Some(&sub.wake), &text).await;
    }
    emit_fired(
        host,
        json!({
            "subscription_id": sub.id,
            "room_id": sub.room_id,
            "wake": sub.wake,
            "deliver_service": sub.deliver_service,
            "kind": kind,
            "late_by_ms": late_by_ms,
            "missed_slots": missed_slots
        }),
    )
    .await;
}

async fn rearm_timer<H: Host + ?Sized>(host: &H, now_ms: i64) {
    let Ok(idx) = store::get_index(host).await else {
        return;
    };
    let mut paused_cache: BTreeMap<String, bool> = BTreeMap::new();
    let mut earliest: Option<i64> = None;
    for id in idx.value.ids {
        let Ok(Some(sub)) = store::get_sub(host, &id).await.map(|o| o.map(|v| v.value)) else {
            continue;
        };
        if !sub.is_enabled() || sub.every_ms <= 0 || sub.due_at_ms <= 0 {
            continue;
        }
        let wake_at = if sub.due_at_ms <= now_ms
            && cached_room_paused(host, &sub.room_id, &mut paused_cache)
                .await
                .unwrap_or(false)
        {
            now_ms.saturating_add(PAUSED_BACKOFF_MS)
        } else {
            sub.due_at_ms
        };
        earliest = min_opt(earliest, wake_at);
    }
    let _ = arm_or_cancel_timer(host, earliest, now_ms).await;
}

async fn arm_or_cancel_timer<H: Host + ?Sized>(
    host: &H,
    earliest: Option<i64>,
    now_ms: i64,
) -> Option<u64> {
    match earliest {
        Some(at) => {
            let delay_ms = compute_coalesced_delay_ms(at, now_ms);
            schedule_next_timer(host, delay_ms).await;
            Some(delay_ms)
        }
        None => {
            cancel_next_timer(host).await;
            None
        }
    }
}

async fn cached_room_paused<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    cache: &mut BTreeMap<String, bool>,
) -> Result<bool, HostError> {
    if room_id.is_empty() {
        return Ok(false);
    }
    if let Some(val) = cache.get(room_id) {
        return Ok(*val);
    }
    let paused = is_room_paused(host, room_id).await?;
    cache.insert(room_id.to_owned(), paused);
    Ok(paused)
}

fn min_opt(cur: Option<i64>, val: i64) -> Option<i64> {
    Some(match cur {
        Some(existing) => existing.min(val),
        None => val,
    })
}

pub(crate) async fn on_event<H: Host + ?Sized>(host: &H, topic: &str, data: Value) {
    match topic {
        TOPIC_LINK_READY => register_link_allowlist(host).await,
        TOPIC_TICK => {
            let _ = reconcile_due(host, host.now_ms()).await;
        }
        TOPIC_SESSION_CLOSED => {
            if let Ok(ev) = decode::<SessionClosedEvent>(data) {
                handle_session_closed(host, ev).await;
            }
        }
        _ => {}
    }
}

async fn handle_session_closed<H: Host + ?Sized>(host: &H, ev: SessionClosedEvent) {
    if ev.closed.is_empty() {
        return;
    }
    let closed_set: BTreeSet<&str> = ev.closed.iter().map(String::as_str).collect();
    let Ok(idx) = store::get_index(host).await else {
        return;
    };
    let mut removed_any = false;
    for id in idx.value.ids {
        let Ok(Some(sub)) = store::get_sub(host, &id).await.map(|o| o.map(|v| v.value)) else {
            continue;
        };
        if sub.room_id != ev.room_id {
            continue;
        }
        let owned_closed = sub.scope == SubscriptionScope::Session
            && closed_set.contains(sub.session_id.as_str());
        let wake_closed = !sub.wake.is_empty() && closed_set.contains(sub.wake.as_str());
        if owned_closed || wake_closed {
            let _ = delete_subscription(host, &sub.id).await;
            call_deliver_lifecycle(host, &sub, "remove").await;
            removed_any = true;
        }
    }
    if removed_any {
        rearm_timer(host, host.now_ms()).await;
    }
}
