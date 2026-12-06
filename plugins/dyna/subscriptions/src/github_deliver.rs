use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::json;

use crate::domain::format_event_notice;
use crate::github_observe::ObservedTransition;
use crate::github_poll::RepoWatch;
use crate::host::{Host, HostError, call_json};
use crate::integrations::{emit_fired, load_tree, try_call_deliver_event, try_deliver_notice};
use crate::manifest::ROOMS_SERVICE;
use crate::models::{DigestEntry, SubscriptionRecord, SubscriptionScope};
use crate::store;
use crate::where_filter::{matches_where, parse_clauses};

#[derive(Default)]
pub(crate) struct DeliverOutcome {
    pub delivered: usize,
    pub errors: usize,
}

#[derive(Deserialize)]
struct RoomReposRes {
    #[serde(default)]
    repos: Vec<RoomRepoItem>,
}

#[derive(Deserialize)]
struct RoomRepoItem {
    repo: String,
    room_id: String,
}

pub(crate) async fn deliver_transitions_best_effort<H: Host + ?Sized>(
    host: &H,
    watch: &RepoWatch,
    subs: &[SubscriptionRecord],
    transitions: &[ObservedTransition],
) -> DeliverOutcome {
    let mut out = DeliverOutcome::default();
    let mut roots: BTreeMap<String, Option<String>> = BTreeMap::new();
    let now = host.now_ms();
    for tx in transitions {
        deliver_one_best_effort(host, tx, (watch, subs), (&mut roots, &mut out), now).await;
    }
    out
}

async fn deliver_one_best_effort<H: Host + ?Sized>(
    host: &H,
    tx: &ObservedTransition,
    scope: (&RepoWatch, &[SubscriptionRecord]),
    state: (&mut BTreeMap<String, Option<String>>, &mut DeliverOutcome),
    now: i64,
) {
    let (watch, subs) = scope;
    let (roots, out) = state;
    let mut notified_sessions: BTreeSet<String> = BTreeSet::new();
    for (room_id, &pr_events) in &watch.rooms {
        for sub in subs {
            if sub.scope != SubscriptionScope::Machine
                && sub.room_id == *room_id
                && sub_matches_tx(sub, tx)
            {
                deliver_to_sub(host, sub, room_id, tx, (&mut notified_sessions, out), now).await;
            }
        }
        if tx.is_pr && pr_events {
            deliver_to_room_root(host, room_id, tx, (roots, &mut notified_sessions, out)).await;
        }
    }
    if watch.machine {
        for sub in subs {
            if sub.scope == SubscriptionScope::Machine && sub_matches_tx(sub, tx) {
                deliver_to_sub(host, sub, "", tx, (&mut notified_sessions, out), now).await;
            }
        }
    }
}

async fn deliver_to_sub<H: Host + ?Sized>(
    host: &H,
    sub: &SubscriptionRecord,
    room_id: &str,
    tx: &ObservedTransition,
    state: (&mut BTreeSet<String>, &mut DeliverOutcome),
    now: i64,
) {
    let (notified_sessions, out) = state;
    if sub.every_ms > 0 {
        match append_github_digest(host, sub, tx, now).await {
            Ok(()) => out.delivered += 1,
            Err(err) => {
                host.log("warn", &format!("github digest write failed for {}: {}", sub.id, err.message));
                out.errors += 1;
            }
        }
        return;
    }
    if sub.deliver_service.is_some() {
        let body = json!({
            "event_id": tx.id,
            "type": tx.event_type,
            "summary": tx.summary,
            "payload": tx.payload,
        });
        match try_call_deliver_event(host, sub, room_id, body).await {
            Ok(()) => {
                let _ = record_sub_fired(host, sub, room_id, &tx.event_type, now).await;
                out.delivered += 1;
            }
            Err(err) => {
                host.log("warn", &format!("github service delivery failed for {}: {}", sub.id, err.message));
                out.errors += 1;
            }
        }
        return;
    }
    if !notified_sessions.insert(sub.wake.clone()) {
        return;
    }
    let notice = format_event_notice(&sub.id, &tx.event_type, &tx.summary);
    match try_deliver_notice(host, &sub.wake, &notice, true, Some(tx.id.clone())).await {
        Ok(()) => {
            let _ = record_sub_fired(host, sub, room_id, &tx.event_type, now).await;
            out.delivered += 1;
        }
        Err(err) => {
            notified_sessions.remove(&sub.wake);
            host.log("warn", &format!("github inbox delivery failed for {}: {}", sub.wake, err.message));
            out.errors += 1;
        }
    }
}

async fn deliver_to_room_root<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    tx: &ObservedTransition,
    state: (
        &mut BTreeMap<String, Option<String>>,
        &mut BTreeSet<String>,
        &mut DeliverOutcome,
    ),
) {
    let (roots, notified_sessions, out) = state;
    let root_id = match lookup_room_root(host, room_id, roots).await {
        Ok(Some(id)) => id,
        Ok(None) => return,
        Err(err) => {
            host.log("warn", &format!("room root lookup failed for {room_id}: {}", err.message));
            out.errors += 1;
            return;
        }
    };
    if !notified_sessions.insert(root_id.clone()) {
        return;
    }
    let text = format!("github event ({}): {}", tx.event_type, tx.summary);
    match try_deliver_notice(host, &root_id, &text, true, Some(tx.id.clone())).await {
        Ok(()) => out.delivered += 1,
        Err(err) => {
            notified_sessions.remove(&root_id);
            host.log("warn", &format!("github root delivery failed for {root_id}: {}", err.message));
            out.errors += 1;
        }
    }
}

async fn append_github_digest<H: Host + ?Sized>(
    host: &H,
    sub: &SubscriptionRecord,
    tx: &ObservedTransition,
    now_ms: i64,
) -> Result<(), HostError> {
    let mut buffer = store::get_digest(host, &sub.id).await?;
    buffer.entries.push(DigestEntry {
        event_type: tx.event_type.clone(),
        summary: tx.summary.clone(),
        payload: tx.payload.clone(),
        received_at_ms: now_ms,
        repo: Some(tx.canon_repo.clone()),
        pinned_wake: (!sub.wake.is_empty()).then(|| sub.wake.clone()),
        pinned_deliver_service: sub.deliver_service.clone(),
    });
    store::put_digest(host, &sub.id, &buffer).await
}

pub(crate) async fn filter_live_digest_entries<H: Host + ?Sized>(
    host: &H,
    sub: &SubscriptionRecord,
    entries: Vec<DigestEntry>,
) -> Vec<DigestEntry> {
    let needs_repo_check = entries.iter().any(|e| e.repo.is_some());
    let authorized = if needs_repo_check {
        load_authorized_room_repos(host).await
    } else {
        None
    };
    entries
        .into_iter()
        .filter(|e| {
            if !e.matches_target(sub) {
                return false;
            }
            let Some(repo) = e.repo.as_deref() else {
                return true;
            };
            let Some(allowed) = authorized.as_ref() else {
                return false;
            };
            if sub.scope == SubscriptionScope::Machine {
                allowed.iter().any(|(_, r)| r == repo)
            } else {
                allowed.contains(&(sub.room_id.clone(), repo.to_owned()))
            }
        })
        .collect()
}

pub(crate) async fn count_live_digest_entries<H: Host + ?Sized>(
    host: &H,
    sub: &SubscriptionRecord,
) -> Result<usize, HostError> {
    let entries = store::get_digest(host, &sub.id).await?.entries;
    if entries.is_empty() {
        return Ok(0);
    }
    Ok(filter_live_digest_entries(host, sub, entries).await.len())
}

async fn load_authorized_room_repos<H: Host + ?Sized>(
    host: &H,
) -> Option<BTreeSet<(String, String)>> {
    let req = json!({ "room_id": "" });
    let res: RoomReposRes = call_json(host, ROOMS_SERVICE, "list_repos", &req).await.ok()?;
    Some(
        res.repos
            .into_iter()
            .map(|r| (r.room_id, r.repo.to_ascii_lowercase()))
            .collect(),
    )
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
