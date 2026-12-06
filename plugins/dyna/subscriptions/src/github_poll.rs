use std::collections::BTreeMap;

use dyna_room::repo::split_repo;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::github_deliver::deliver_transitions_best_effort;
use crate::github_observe::observe_repo;
use crate::host::{Gate, Host, HostError, call_json};
use crate::integrations::{cancel_github_poll_timer, try_schedule_github_poll_timer};
use crate::manifest::{GITHUB_POLL_INTERVAL_MS, ROOMS_SERVICE};
use crate::models::{EventFields, SubscriptionRecord, SubscriptionScope};
use crate::store::{self, GITHUB_SNAP_PREFIX, NS_GITHUB_SNAP};
use crate::where_filter::{WhereKey, matches_where, parse_clauses};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollGithubRes {
    pub repos_polled: usize,
    pub seeded: usize,
    pub events_emitted: usize,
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
    #[serde(default)]
    pr_events: bool,
}

pub(crate) struct RepoWatch {
    pub display_repo: String,
    pub rooms: BTreeMap<String, bool>,
    pub machine: bool,
}

pub(crate) enum WatchPlan {
    Unavailable,
    Active(BTreeMap<String, RepoWatch>),
}

pub(crate) async fn rearm_github_timer<H: Host + ?Sized>(host: &H, gate: &Gate) {
    let subs = match store::list_subs(host).await {
        Ok(list) => list,
        Err(_) => {
            ensure_timer_armed(host, gate).await;
            return;
        }
    };
    match build_watch_plan(host, &subs).await {
        Ok(WatchPlan::Unavailable) => clear_timer(host, gate).await,
        Ok(WatchPlan::Active(watched)) => {
            prune_unwatched_snapshots(host, &watched).await;
            if watched.is_empty() {
                clear_timer(host, gate).await;
            } else {
                ensure_timer_armed(host, gate).await;
            }
        }
        Err(_) => ensure_timer_armed(host, gate).await,
    }
}

async fn ensure_timer_armed<H: Host + ?Sized>(host: &H, gate: &Gate) {
    let now = host.now_ms();
    if gate.github_poll_due_at() > now {
        return;
    }
    if try_schedule_github_poll_timer(host, GITHUB_POLL_INTERVAL_MS)
        .await
        .is_ok()
    {
        let next_due = now.saturating_add(i64::try_from(GITHUB_POLL_INTERVAL_MS).unwrap_or(i64::MAX));
        gate.set_github_poll_due_at(next_due);
    }
}

async fn clear_timer<H: Host + ?Sized>(host: &H, gate: &Gate) {
    gate.set_github_poll_due_at(0);
    cancel_github_poll_timer(host).await;
}

async fn schedule_next_cycle<H: Host + ?Sized>(host: &H, gate: &Gate) {
    let now = host.now_ms();
    if try_schedule_github_poll_timer(host, GITHUB_POLL_INTERVAL_MS)
        .await
        .is_ok()
    {
        let next_due = now.saturating_add(i64::try_from(GITHUB_POLL_INTERVAL_MS).unwrap_or(i64::MAX));
        gate.set_github_poll_due_at(next_due);
    } else {
        gate.set_github_poll_due_at(0);
    }
}

pub(crate) async fn poll_github<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
) -> Result<PollGithubRes, HostError> {
    let _hold = gate.hold().await;
    let subs = match store::list_subs(host).await {
        Ok(list) => list,
        Err(err) => {
            host.log("warn", &format!("github poll failed to list subs: {}", err.message));
            schedule_next_cycle(host, gate).await;
            return Ok(PollGithubRes {
                errors: 1,
                ..Default::default()
            });
        }
    };
    let watched = match build_watch_plan(host, &subs).await {
        Ok(WatchPlan::Unavailable) => {
            clear_timer(host, gate).await;
            return Ok(PollGithubRes::default());
        }
        Ok(WatchPlan::Active(map)) => map,
        Err(err) => {
            host.log("warn", &format!("github poll failed to list room repos: {}", err.message));
            schedule_next_cycle(host, gate).await;
            return Ok(PollGithubRes {
                errors: 1,
                ..Default::default()
            });
        }
    };
    prune_unwatched_snapshots(host, &watched).await;
    if watched.is_empty() {
        clear_timer(host, gate).await;
        return Ok(PollGithubRes::default());
    }
    let mut res = PollGithubRes::default();
    for (canon, watch) in &watched {
        poll_one_repo(host, canon, watch, &mut res).await;
    }
    schedule_next_cycle(host, gate).await;
    Ok(res)
}

async fn poll_one_repo<H: Host + ?Sized>(
    host: &H,
    canon: &str,
    watch: &RepoWatch,
    res: &mut PollGithubRes,
) {
    match observe_repo(host, canon, &watch.display_repo).await {
        Ok(outcome) => {
            res.repos_polled += 1;
            if outcome.seeded {
                res.seeded += 1;
            }
            if !outcome.transitions.is_empty() {
                deliver_with_live_eligibility(host, canon, &outcome.transitions, res).await;
            }
        }
        Err(err) => {
            host.log(
                "warn",
                &format!("github observe failed for {}: {}", watch.display_repo, err.message),
            );
            res.errors += 1;
        }
    }
}

async fn deliver_with_live_eligibility<H: Host + ?Sized>(
    host: &H,
    canon: &str,
    transitions: &[crate::github_observe::ObservedTransition],
    res: &mut PollGithubRes,
) {
    let Ok(live_subs) = store::list_subs(host).await else {
        res.errors += 1;
        return;
    };
    let live_watched = match build_watch_plan(host, &live_subs).await {
        Ok(WatchPlan::Active(map)) => map,
        Ok(WatchPlan::Unavailable) => return,
        Err(err) => {
            host.log(
                "warn",
                &format!("github delivery skipped: live room repos failed: {}", err.message),
            );
            res.errors += 1;
            return;
        }
    };
    let Some(live_watch) = live_watched.get(canon) else {
        return;
    };
    let delivered =
        deliver_transitions_best_effort(host, live_watch, &live_subs, transitions).await;
    res.events_emitted += delivered.delivered;
    res.errors += delivered.errors;
}

async fn prune_unwatched_snapshots<H: Host + ?Sized>(
    host: &H,
    watched: &BTreeMap<String, RepoWatch>,
) {
    let Ok(keys) = store::list_keys(host, NS_GITHUB_SNAP, GITHUB_SNAP_PREFIX).await else {
        return;
    };
    for key in keys {
        if let Some(canon) = key.strip_prefix(GITHUB_SNAP_PREFIX)
            && !watched.contains_key(canon)
        {
            let _ = store::delete_key(host, NS_GITHUB_SNAP, key).await;
        }
    }
}

pub(crate) async fn build_watch_plan<H: Host + ?Sized>(
    host: &H,
    subs: &[SubscriptionRecord],
) -> Result<WatchPlan, HostError> {
    let req = json!({ "room_id": "" });
    let repos_res: RoomReposRes = match call_json(host, ROOMS_SERVICE, "list_repos", &req).await {
        Ok(res) => res,
        Err(err) if err.code == "service_not_found" => return Ok(WatchPlan::Unavailable),
        Err(err) => return Err(err),
    };
    let mut watched: BTreeMap<String, RepoWatch> = BTreeMap::new();
    for item in repos_res.repos {
        if item.room_id.trim().is_empty() || split_repo(&item.repo).is_none() {
            continue;
        }
        let room_sub = subs.iter().any(|s| {
            s.scope != SubscriptionScope::Machine
                && s.room_id == item.room_id
                && sub_matches_repo(s, &item.repo)
        });
        let machine_sub = subs
            .iter()
            .any(|s| s.scope == SubscriptionScope::Machine && sub_matches_repo(s, &item.repo));
        if !item.pr_events && !room_sub && !machine_sub {
            continue;
        }
        let canon = item.repo.to_ascii_lowercase();
        let entry = watched.entry(canon).or_insert_with(|| RepoWatch {
            display_repo: item.repo.clone(),
            rooms: BTreeMap::new(),
            machine: false,
        });
        if item.pr_events || room_sub {
            let flag = entry.rooms.entry(item.room_id).or_insert(false);
            *flag |= item.pr_events;
        }
        entry.machine |= machine_sub;
    }
    Ok(WatchPlan::Active(watched))
}

fn sub_matches_repo(sub: &SubscriptionRecord, repo: &str) -> bool {
    if !sub_watches_github(sub) {
        return false;
    }
    let Ok(clauses) = parse_clauses(&sub.where_clauses) else {
        return false;
    };
    let repo_clauses: Vec<_> = clauses
        .into_iter()
        .filter(|c| c.key == WhereKey::Repo)
        .collect();
    if repo_clauses.is_empty() {
        return true;
    }
    let field = EventFields {
        repo: repo.to_owned(),
        ..Default::default()
    };
    matches_where(&repo_clauses, &[field])
}

fn sub_watches_github(sub: &SubscriptionRecord) -> bool {
    sub.is_enabled()
        && sub
            .on
            .iter()
            .any(|ev| ev.starts_with("pr.") || ev.starts_with("issue."))
}
