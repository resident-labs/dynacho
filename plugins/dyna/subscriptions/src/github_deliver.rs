use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::domain::format_event_notice;
use crate::github_observe::ObservedTransition;
use crate::github_poll::RepoWatch;
use crate::host::{Host, HostError};
use crate::integrations::{emit_fired, load_tree, try_call_deliver_event, try_deliver_notice};
use crate::models::{DigestEntry, SubscriptionRecord, SubscriptionScope};
use crate::store;
use crate::where_filter::{matches_where, parse_clauses};

#[derive(Default)]
pub(crate) struct DeliverOutcome {
    pub delivered: usize,
    pub errors: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PlannedDestination {
    pub key: String,
    pub kind: PlannedDestKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum PlannedDestKind {
    SubDigest {
        sub_id: String,
        #[serde(default)]
        room_id: String,
        #[serde(default)]
        wake: String,
        #[serde(default)]
        deliver_service: Option<String>,
    },
    SubService {
        sub_id: String,
        #[serde(default)]
        room_id: String,
        deliver_service: String,
        #[serde(default)]
        deliver_owner: String,
        #[serde(default)]
        key: String,
        #[serde(default)]
        latest: bool,
    },
    SubInbox {
        sub_id: String,
        #[serde(default)]
        room_id: String,
        wake: String,
    },
    RoomRoot {
        #[serde(default)]
        room_id: String,
        root_id: String,
    },
}

pub(crate) async fn plan_destinations_for_tx<H: Host + ?Sized>(
    host: &H,
    tx: &ObservedTransition,
    watch: &RepoWatch,
    subs: &[SubscriptionRecord],
    roots: &mut BTreeMap<String, Option<String>>,
) -> Result<Vec<PlannedDestination>, HostError> {
    let mut out = Vec::new();
    let mut seen_keys = BTreeSet::new();
    for (room_id, &pr_events) in &watch.rooms {
        for sub in subs {
            if sub.scope != SubscriptionScope::Machine
                && sub.room_id == *room_id
                && sub_matches_tx(sub, tx)
            {
                push_sub_dest(sub, room_id, &mut seen_keys, &mut out);
            }
        }
        if tx.is_pr && pr_events {
            if let Some(root_id) = lookup_room_root(host, room_id, roots).await? {
                let key = format!("room_root:{room_id}:{root_id}");
                if seen_keys.insert(key.clone()) {
                    out.push(PlannedDestination {
                        key,
                        kind: PlannedDestKind::RoomRoot {
                            room_id: room_id.clone(),
                            root_id,
                        },
                    });
                }
            }
        }
    }
    if watch.machine {
        for sub in subs {
            if sub.scope == SubscriptionScope::Machine && sub_matches_tx(sub, tx) {
                push_sub_dest(sub, "", &mut seen_keys, &mut out);
            }
        }
    }
    Ok(out)
}

pub(crate) async fn deliver_pending_transitions<H: Host + ?Sized>(
    host: &H,
    watched: &BTreeMap<String, RepoWatch>,
    subs: &[SubscriptionRecord],
) -> DeliverOutcome {
    let now = host.now_ms();
    store::prune_expired_github_producer_rows(host, now).await;
    let mut out = DeliverOutcome::default();
    let transitions = match store::list_github_transitions(host).await {
        Ok(list) => list,
        Err(err) => {
            host.log("warn", &format!("failed to list github transitions: {}", err.message));
            out.errors += 1;
            return out;
        }
    };
    let sub_map: BTreeMap<&str, &SubscriptionRecord> =
        subs.iter().map(|s| (s.id.as_str(), s)).collect();
    let mut blocked_dests: BTreeSet<String> = BTreeSet::new();
    for tx in transitions {
        let past_horizon = tx.observed_at_ms > 0
            && now >= tx.observed_at_ms.saturating_add(store::RETRY_HORIZON_MS);
        let expired = tx.expires_at_ms > 0 && now >= tx.expires_at_ms;
        if past_horizon || expired {
            let _ = store::delete_github_transition(host, &tx.id).await;
            continue;
        }
        let Some(watch) = watched.get(&tx.canon_repo) else {
            let _ = store::delete_github_transition(host, &tx.id).await;
            continue;
        };
        deliver_one_transition(
            host,
            &tx,
            (watch, &sub_map),
            (&mut blocked_dests, &mut out),
            now,
        )
        .await;
    }
    out
}

async fn deliver_one_transition<H: Host + ?Sized>(
    host: &H,
    tx: &ObservedTransition,
    auth: (&RepoWatch, &BTreeMap<&str, &SubscriptionRecord>),
    state: (&mut BTreeSet<String>, &mut DeliverOutcome),
    now: i64,
) {
    let (blocked_dests, out) = state;
    let mut all_ok = true;
    let del_expires = if tx.expires_at_ms > 0 {
        tx.expires_at_ms
    } else {
        now.saturating_add(store::SINK_TTL_MS)
    };
    for dest in &tx.destinations {
        if blocked_dests.contains(&dest.key) {
            all_ok = false;
            continue;
        }
        match store::is_github_delivered(host, &tx.id, &dest.key, now).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(err) => {
                host.log("warn", &format!("delivered check failed for {}: {}", dest.key, err.message));
                blocked_dests.insert(dest.key.clone());
                out.errors += 1;
                all_ok = false;
                continue;
            }
        }
        match execute_destination(host, tx, dest, auth, now).await {
            Ok(sent) => {
                if let Err(err) = store::mark_github_delivered(host, &tx.id, &dest.key, del_expires).await {
                    host.log("warn", &format!("failed to mark delivered {}: {}", dest.key, err.message));
                    blocked_dests.insert(dest.key.clone());
                    out.errors += 1;
                    all_ok = false;
                } else if sent {
                    out.delivered += 1;
                }
            }
            Err(err) => {
                host.log("warn", &format!("delivery failed for {}: {}", dest.key, err.message));
                blocked_dests.insert(dest.key.clone());
                out.errors += 1;
                all_ok = false;
            }
        }
    }
    if all_ok {
        let _ = store::delete_github_transition(host, &tx.id).await;
    }
}

fn push_sub_dest(
    sub: &SubscriptionRecord,
    room_id: &str,
    seen: &mut BTreeSet<String>,
    out: &mut Vec<PlannedDestination>,
) {
    let (key, kind) = if sub.every_ms > 0 {
        (
            format!("digest:{}", sub.id),
            PlannedDestKind::SubDigest {
                sub_id: sub.id.clone(),
                room_id: room_id.to_owned(),
                wake: sub.wake.clone(),
                deliver_service: sub.deliver_service.clone(),
            },
        )
    } else if let Some(svc) = sub.deliver_service.as_ref() {
        (
            format!("svc:{}", sub.id),
            PlannedDestKind::SubService {
                sub_id: sub.id.clone(),
                room_id: room_id.to_owned(),
                deliver_service: svc.clone(),
                deliver_owner: sub.deliver_owner.clone(),
                key: sub.key.clone(),
                latest: sub.latest,
            },
        )
    } else {
        (
            format!("sub_inbox:{}:{}", sub.id, sub.wake),
            PlannedDestKind::SubInbox {
                sub_id: sub.id.clone(),
                room_id: room_id.to_owned(),
                wake: sub.wake.clone(),
            },
        )
    };
    if seen.insert(key.clone()) {
        out.push(PlannedDestination { key, kind });
    }
}

async fn lookup_room_root<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    cache: &mut BTreeMap<String, Option<String>>,
) -> Result<Option<String>, HostError> {
    if let Some(found) = cache.get(room_id) {
        return Ok(found.clone());
    }
    let tree = load_tree(host, room_id).await?;
    let root_id = tree
        .nodes
        .values()
        .find(|n| n.parent_id.is_none())
        .map(|n| n.session_id.clone());
    cache.insert(room_id.to_owned(), root_id.clone());
    Ok(root_id)
}

fn sub_matches_tx(sub: &SubscriptionRecord, tx: &ObservedTransition) -> bool {
    if !sub.is_enabled() || !sub.on.iter().any(|name| name == &tx.event_type) {
        return false;
    }
    let Ok(clauses) = parse_clauses(&sub.where_clauses) else {
        return false;
    };
    matches_where(&clauses, &tx.fields)
}

fn repo_authorized_for_sub(watch: &RepoWatch, room_id: &str) -> bool {
    if room_id.is_empty() {
        watch.machine
    } else {
        watch.rooms.contains_key(room_id)
    }
}

async fn execute_destination<H: Host + ?Sized>(
    host: &H,
    tx: &ObservedTransition,
    dest: &PlannedDestination,
    auth: (&RepoWatch, &BTreeMap<&str, &SubscriptionRecord>),
    now_ms: i64,
) -> Result<bool, HostError> {
    let (watch, sub_map) = auth;
    match &dest.kind {
        PlannedDestKind::SubDigest { .. } => {
            deliver_sub_digest(host, tx, &dest.kind, (watch, sub_map), now_ms).await
        }
        PlannedDestKind::SubService { .. } => {
            deliver_sub_service(host, tx, &dest.kind, (watch, sub_map), now_ms).await
        }
        PlannedDestKind::SubInbox {
            sub_id,
            room_id,
            wake,
        } => {
            let Some(sub) = live_sub(sub_map, sub_id)
                .filter(|s| s.every_ms == 0 && s.deliver_service.is_none() && s.wake == *wake)
            else {
                return Ok(false);
            };
            if !repo_authorized_for_sub(watch, room_id) {
                return Ok(false);
            }
            let notice = format_event_notice(&sub.id, &tx.event_type, &tx.summary);
            try_deliver_notice(host, wake, &notice, true, Some(tx.id.clone())).await?;
            record_sub_fired(host, sub, room_id, &tx.event_type, now_ms).await?;
            Ok(true)
        }
        PlannedDestKind::RoomRoot { room_id, root_id } => {
            if !watch.rooms.get(room_id).copied().unwrap_or(false) {
                return Ok(false);
            }
            let text = format!("github event ({}): {}", tx.event_type, tx.summary);
            try_deliver_notice(host, root_id, &text, true, Some(tx.id.clone())).await?;
            Ok(true)
        }
    }
}

async fn deliver_sub_digest<H: Host + ?Sized>(
    host: &H,
    tx: &ObservedTransition,
    kind: &PlannedDestKind,
    auth: (&RepoWatch, &BTreeMap<&str, &SubscriptionRecord>),
    now_ms: i64,
) -> Result<bool, HostError> {
    let PlannedDestKind::SubDigest {
        sub_id,
        room_id,
        wake,
        deliver_service,
    } = kind
    else {
        return Ok(false);
    };
    let (watch, sub_map) = auth;
    let Some(sub) = live_sub(sub_map, sub_id)
        .filter(|s| s.every_ms > 0 && s.wake == *wake && s.deliver_service == *deliver_service)
    else {
        return Ok(false);
    };
    if !repo_authorized_for_sub(watch, room_id) {
        return Ok(false);
    }
    let expires_at_ms = if tx.expires_at_ms > 0 {
        tx.expires_at_ms
    } else {
        now_ms.saturating_add(store::SINK_TTL_MS)
    };
    let record = store::DigestEventRecord {
        entry: DigestEntry {
            event_type: tx.event_type.clone(),
            summary: tx.summary.clone(),
            payload: tx.payload.clone(),
            received_at_ms: if tx.observed_at_ms > 0 { tx.observed_at_ms } else { now_ms },
            pinned_wake: (!wake.is_empty()).then(|| wake.clone()),
            pinned_deliver_service: deliver_service.clone(),
        },
        expires_at_ms,
    };
    store::put_digest_event(host, &sub.id, &tx.id, &record).await?;
    Ok(true)
}

async fn deliver_sub_service<H: Host + ?Sized>(
    host: &H,
    tx: &ObservedTransition,
    kind: &PlannedDestKind,
    auth: (&RepoWatch, &BTreeMap<&str, &SubscriptionRecord>),
    now_ms: i64,
) -> Result<bool, HostError> {
    let PlannedDestKind::SubService {
        sub_id,
        room_id,
        deliver_service,
        deliver_owner,
        key,
        latest,
    } = kind
    else {
        return Ok(false);
    };
    let (watch, sub_map) = auth;
    let Some(sub) = live_sub(sub_map, sub_id).filter(|s| {
        s.every_ms == 0
            && s.deliver_service.as_deref() == Some(deliver_service.as_str())
            && s.deliver_owner == *deliver_owner
            && s.key == *key
            && s.latest == *latest
    }) else {
        return Ok(false);
    };
    if !repo_authorized_for_sub(watch, room_id) {
        return Ok(false);
    }
    let body = json!({
        "event_id": tx.id,
        "observed_at_ms": tx.observed_at_ms,
        "expires_at_ms": tx.expires_at_ms,
        "type": tx.event_type,
        "summary": tx.summary,
        "payload": tx.payload,
    });
    try_call_deliver_event(host, sub, room_id, body).await?;
    record_sub_fired(host, sub, room_id, &tx.event_type, now_ms).await?;
    Ok(true)
}

fn live_sub<'a>(
    sub_map: &BTreeMap<&str, &'a SubscriptionRecord>,
    sub_id: &str,
) -> Option<&'a SubscriptionRecord> {
    sub_map.get(sub_id).copied().filter(|sub| sub.is_enabled())
}

async fn record_sub_fired<H: Host + ?Sized>(
    host: &H,
    sub: &SubscriptionRecord,
    room_id: &str,
    event_type: &str,
    now_ms: i64,
) -> Result<(), HostError> {
    if let Some(mut stored) = store::get_sub(host, &sub.id).await? {
        stored.last_at_ms = now_ms;
        stored.updated_at_ms = now_ms;
        let _ = store::put_sub(host, &stored).await;
    }
    emit_fired(
        host,
        json!({
            "subscription_id": sub.id,
            "room_id": room_id,
            "wake": sub.wake,
            "deliver_service": sub.deliver_service,
            "kind": event_type,
            "late_by_ms": 0,
            "missed_slots": 0
        }),
    )
    .await;
    Ok(())
}
