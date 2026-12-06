use std::collections::{BTreeMap, BTreeSet};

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

enum DestKind<'a> {
    SubDigest(&'a SubscriptionRecord),
    SubService(&'a SubscriptionRecord, String),
    SubInbox(&'a SubscriptionRecord, String),
    RoomRoot(String),
}

struct Destination<'a> {
    key: String,
    kind: DestKind<'a>,
}

pub(crate) async fn deliver_pending_transitions<H: Host + ?Sized>(
    host: &H,
    watched: &BTreeMap<String, RepoWatch>,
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
    let mut roots: BTreeMap<String, Result<Option<String>, HostError>> = BTreeMap::new();
    for tx in transitions {
        let Some(watch) = watched.get(&tx.canon_repo) else {
            let _ = store::delete_github_transition(host, &tx.id).await;
            continue;
        };
        deliver_one_transition(host, &tx, watch, subs, (&mut roots, &mut out)).await;
    }
    out
}

async fn deliver_one_transition<H: Host + ?Sized>(
    host: &H,
    tx: &ObservedTransition,
    watch: &RepoWatch,
    subs: &[SubscriptionRecord],
    state: (
        &mut BTreeMap<String, Result<Option<String>, HostError>>,
        &mut DeliverOutcome,
    ),
) {
    let (roots, out) = state;
    let (destinations, mut all_ok) = resolve_destinations(host, tx, watch, subs, roots).await;
    if !all_ok {
        out.errors += 1;
    }
    let now = host.now_ms();
    for dest in destinations {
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
        match execute_destination(host, tx, &dest, now).await {
            Ok(()) => {
                if let Err(err) = store::mark_github_delivered(host, &tx.id, &dest.key).await {
                    host.log("warn", &format!("failed to mark delivered {}: {}", dest.key, err.message));
                    out.errors += 1;
                    all_ok = false;
                } else {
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

async fn resolve_destinations<'a, H: Host + ?Sized>(
    host: &H,
    tx: &ObservedTransition,
    watch: &RepoWatch,
    subs: &'a [SubscriptionRecord],
    roots: &mut BTreeMap<String, Result<Option<String>, HostError>>,
) -> (Vec<Destination<'a>>, bool) {
    let mut out = Vec::new();
    let mut seen_keys = BTreeSet::new();
    let mut all_ok = true;
    for (room_id, &pr_events) in &watch.rooms {
        for sub in subs {
            if sub.scope == SubscriptionScope::Machine || sub.room_id != *room_id {
                continue;
            }
            if sub_matches_tx(sub, tx) {
                push_sub_dest(sub, room_id, &mut seen_keys, &mut out);
            }
        }
        if tx.is_pr && pr_events {
            match lookup_room_root(host, room_id, roots).await {
                Ok(Some(root_id)) => {
                    let key = format!("inbox:{root_id}");
                    if seen_keys.insert(key.clone()) {
                        out.push(Destination {
                            key,
                            kind: DestKind::RoomRoot(root_id),
                        });
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    host.log("warn", &format!("room root lookup failed for {room_id}: {}", err.message));
                    all_ok = false;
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
    (out, all_ok)
}

fn push_sub_dest<'a>(
    sub: &'a SubscriptionRecord,
    room_id: &str,
    seen: &mut BTreeSet<String>,
    out: &mut Vec<Destination<'a>>,
) {
    let (key, kind) = if sub.every_ms > 0 {
        (format!("digest:{}", sub.id), DestKind::SubDigest(sub))
    } else if sub.deliver_service.is_some() {
        (
            format!("svc:{}", sub.id),
            DestKind::SubService(sub, room_id.to_owned()),
        )
    } else {
        (
            format!("inbox:{}", sub.wake),
            DestKind::SubInbox(sub, room_id.to_owned()),
        )
    };
    if seen.insert(key.clone()) {
        out.push(Destination { key, kind });
    }
}

async fn lookup_room_root<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    cache: &mut BTreeMap<String, Result<Option<String>, HostError>>,
) -> Result<Option<String>, HostError> {
    if !cache.contains_key(room_id) {
        let loaded = load_tree(host, room_id).await.map(|tree| {
            tree.nodes
                .values()
                .find(|n| n.parent_id.is_none())
                .map(|n| n.session_id.clone())
        });
        cache.insert(room_id.to_owned(), loaded);
    }
    cache
        .get(room_id)
        .cloned()
        .unwrap_or_else(|| Ok(None))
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
    dest: &Destination<'_>,
    now_ms: i64,
) -> Result<(), HostError> {
    match &dest.kind {
        DestKind::SubDigest(sub) => {
            let mut buffer = store::get_digest(host, &sub.id).await?;
            buffer.entries.push(DigestEntry {
                event_type: tx.event_type.clone(),
                summary: tx.summary.clone(),
                payload: tx.payload.clone(),
                received_at_ms: now_ms,
            });
            store::put_digest(host, &sub.id, &buffer).await
        }
        DestKind::SubService(sub, room_id) => {
            let body = json!({
                "event_id": tx.id,
                "type": tx.event_type,
                "summary": tx.summary,
                "payload": tx.payload,
            });
            try_call_deliver_event(host, sub, room_id, body).await?;
            record_sub_fired(host, sub, room_id, &tx.event_type, now_ms).await
        }
        DestKind::SubInbox(sub, room_id) => {
            let notice = format_event_notice(&sub.id, &tx.event_type, &tx.summary);
            try_deliver_notice(host, &sub.wake, &notice, true, Some(tx.id.clone())).await?;
            record_sub_fired(host, sub, room_id, &tx.event_type, now_ms).await
        }
        DestKind::RoomRoot(root_id) => {
            let text = format!("github event ({}): {}", tx.event_type, tx.summary);
            try_deliver_notice(host, root_id, &text, true, Some(tx.id.clone())).await
        }
    }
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
