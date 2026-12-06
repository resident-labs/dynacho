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
    SubDigest { sub_id: String },
    SubService { sub_id: String, room_id: String },
    SubInbox { sub_id: String, room_id: String },
    RoomRoot { root_id: String },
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
                let key = format!("inbox:{root_id}");
                if seen_keys.insert(key.clone()) {
                    out.push(PlannedDestination {
                        key,
                        kind: PlannedDestKind::RoomRoot { root_id },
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
    subs: &[SubscriptionRecord],
) -> DeliverOutcome {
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
    for tx in transitions {
        deliver_one_transition(host, &tx, &sub_map, &mut out).await;
    }
    out
}

async fn deliver_one_transition<H: Host + ?Sized>(
    host: &H,
    tx: &ObservedTransition,
    sub_map: &BTreeMap<&str, &SubscriptionRecord>,
    out: &mut DeliverOutcome,
) {
    let mut all_ok = true;
    let now = host.now_ms();
    for dest in &tx.destinations {
        match store::is_github_delivered(host, &tx.id, &dest.key).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(err) => {
                host.log("warn", &format!("delivered check failed for {}: {}", dest.key, err.message));
                out.errors += 1;
                all_ok = false;
                continue;
            }
        }
        match execute_destination(host, tx, dest, sub_map, now).await {
            Ok(sent) => {
                if let Err(err) = store::mark_github_delivered(host, &tx.id, &dest.key).await {
                    host.log("warn", &format!("failed to mark delivered {}: {}", dest.key, err.message));
                    out.errors += 1;
                    all_ok = false;
                } else if sent {
                    out.delivered += 1;
                }
            }
            Err(err) => {
                host.log("warn", &format!("delivery failed for {}: {}", dest.key, err.message));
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
            },
        )
    } else if sub.deliver_service.is_some() {
        (
            format!("svc:{}", sub.id),
            PlannedDestKind::SubService {
                sub_id: sub.id.clone(),
                room_id: room_id.to_owned(),
            },
        )
    } else {
        (
            format!("inbox:{}", sub.wake),
            PlannedDestKind::SubInbox {
                sub_id: sub.id.clone(),
                room_id: room_id.to_owned(),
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

async fn execute_destination<H: Host + ?Sized>(
    host: &H,
    tx: &ObservedTransition,
    dest: &PlannedDestination,
    sub_map: &BTreeMap<&str, &SubscriptionRecord>,
    now_ms: i64,
) -> Result<bool, HostError> {
    match &dest.kind {
        PlannedDestKind::SubDigest { sub_id } => {
            let Some(sub) = live_sub(sub_map, sub_id) else {
                return Ok(false);
            };
            deliver_digest(host, sub, tx, now_ms).await?;
            Ok(true)
        }
        PlannedDestKind::SubService { sub_id, room_id } => {
            let Some(sub) = live_sub(sub_map, sub_id) else {
                return Ok(false);
            };
            let body = json!({
                "event_id": tx.id,
                "type": tx.event_type,
                "summary": tx.summary,
                "payload": tx.payload,
            });
            try_call_deliver_event(host, sub, room_id, body).await?;
            record_sub_fired(host, sub, room_id, &tx.event_type, now_ms).await?;
            Ok(true)
        }
        PlannedDestKind::SubInbox { sub_id, room_id } => {
            let Some(sub) = live_sub(sub_map, sub_id) else {
                return Ok(false);
            };
            let notice = format_event_notice(&sub.id, &tx.event_type, &tx.summary);
            try_deliver_notice(host, &sub.wake, &notice, true, Some(tx.id.clone())).await?;
            record_sub_fired(host, sub, room_id, &tx.event_type, now_ms).await?;
            Ok(true)
        }
        PlannedDestKind::RoomRoot { root_id } => {
            let text = format!("github event ({}): {}", tx.event_type, tx.summary);
            try_deliver_notice(host, root_id, &text, true, Some(tx.id.clone())).await?;
            Ok(true)
        }
    }
}

fn live_sub<'a>(
    sub_map: &BTreeMap<&str, &'a SubscriptionRecord>,
    sub_id: &str,
) -> Option<&'a SubscriptionRecord> {
    sub_map.get(sub_id).copied().filter(|sub| sub.is_enabled())
}

async fn deliver_digest<H: Host + ?Sized>(
    host: &H,
    sub: &SubscriptionRecord,
    tx: &ObservedTransition,
    now_ms: i64,
) -> Result<(), HostError> {
    if store::is_digest_accepted(host, &sub.id, &tx.id).await? {
        return Ok(());
    }
    let mut buffer = store::get_digest(host, &sub.id).await?;
    buffer.entries.push(DigestEntry {
        event_type: tx.event_type.clone(),
        summary: tx.summary.clone(),
        payload: tx.payload.clone(),
        received_at_ms: now_ms,
    });
    store::put_digest(host, &sub.id, &buffer).await?;
    store::mark_digest_accepted(host, &sub.id, &tx.id).await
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
