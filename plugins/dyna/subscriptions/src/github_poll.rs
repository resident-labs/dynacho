use std::collections::{BTreeMap, BTreeSet};

use dyna_room::render::wrap_outside;
use dyna_room::repo::split_repo;
use nacho_contracts::services;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::domain::format_event_notice;
use crate::host::{Gate, Host, HostError, call_json};
use crate::integrations::{
    cancel_github_poll_timer, emit_fired, load_tree, schedule_github_poll_timer,
    try_call_deliver_event, try_deliver_notice,
};
use crate::manifest::{GITHUB_POLL_INTERVAL_MS, ROOMS_SERVICE};
use crate::models::{DigestEntry, EventFields, SubscriptionRecord, SubscriptionScope};
use crate::store::{self, GITHUB_SNAP_PREFIX, NS_GITHUB_SNAP};
use crate::where_filter::{WhereKey, matches_where, parse_clauses};

const MAX_POLL_PAGES: u32 = 20;
const PER_PAGE: u32 = 100;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollGithubRes {
    pub repos_polled: usize,
    pub seeded: usize,
    pub events_emitted: usize,
    pub errors: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GithubRepoSnapshot {
    #[serde(default)]
    pub prs: BTreeMap<u64, PrSnapshot>,
    #[serde(default)]
    pub issues: BTreeMap<u64, IssueSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PrSnapshot {
    pub number: u64,
    pub title: String,
    pub state: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub merged: bool,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub head: String,
    #[serde(default)]
    pub head_sha: String,
    #[serde(default)]
    pub base: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct IssueSnapshot {
    pub number: u64,
    pub title: String,
    pub state: String,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub labels: Vec<String>,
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

struct RepoWatch {
    display_repo: String,
    rooms: BTreeMap<String, bool>,
    machine: bool,
}

enum WatchPlan {
    Unavailable,
    Active(BTreeMap<String, RepoWatch>),
}

struct ObservedEvent {
    event_id: String,
    event_type: String,
    fields: Vec<EventFields>,
    summary: String,
    payload: Value,
    is_pr: bool,
}

pub(crate) async fn rearm_github_timer<H: Host + ?Sized>(host: &H) {
    let subs = match store::list_subs(host).await {
        Ok(list) => list,
        Err(_) => {
            ensure_timer_armed(host).await;
            return;
        }
    };
    match build_watch_plan(host, &subs).await {
        Ok(WatchPlan::Unavailable) => clear_timer_if_set(host).await,
        Ok(WatchPlan::Active(watched)) if watched.is_empty() => clear_timer_if_set(host).await,
        Ok(WatchPlan::Active(_)) | Err(_) => ensure_timer_armed(host).await,
    }
}

async fn ensure_timer_armed<H: Host + ?Sized>(host: &H) {
    let now = host.now_ms();
    let due_at = store::get_github_poll_due_at(host).await.unwrap_or(0);
    if due_at > now {
        return;
    }
    let next_due = now.saturating_add(i64::try_from(GITHUB_POLL_INTERVAL_MS).unwrap_or(i64::MAX));
    let _ = store::put_github_poll_due_at(host, next_due).await;
    schedule_github_poll_timer(host, GITHUB_POLL_INTERVAL_MS).await;
}

async fn clear_timer_if_set<H: Host + ?Sized>(host: &H) {
    let due_at = store::get_github_poll_due_at(host).await.unwrap_or(0);
    if due_at > 0 {
        let _ = store::put_github_poll_due_at(host, 0).await;
    }
    cancel_github_poll_timer(host).await;
}

async fn schedule_next_cycle<H: Host + ?Sized>(host: &H) {
    let now = host.now_ms();
    let next_due = now.saturating_add(i64::try_from(GITHUB_POLL_INTERVAL_MS).unwrap_or(i64::MAX));
    let _ = store::put_github_poll_due_at(host, next_due).await;
    schedule_github_poll_timer(host, GITHUB_POLL_INTERVAL_MS).await;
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
            schedule_next_cycle(host).await;
            return Ok(PollGithubRes {
                errors: 1,
                ..Default::default()
            });
        }
    };
    let watched = match build_watch_plan(host, &subs).await {
        Ok(WatchPlan::Unavailable) => {
            clear_timer_if_set(host).await;
            return Ok(PollGithubRes::default());
        }
        Ok(WatchPlan::Active(map)) => map,
        Err(err) => {
            host.log("warn", &format!("github poll failed to list room repos: {}", err.message));
            schedule_next_cycle(host).await;
            return Ok(PollGithubRes {
                errors: 1,
                ..Default::default()
            });
        }
    };
    prune_unwatched_snapshots(host, &watched).await;
    if watched.is_empty() {
        clear_timer_if_set(host).await;
        return Ok(PollGithubRes::default());
    }
    let mut res = PollGithubRes::default();
    for (canon, watch) in &watched {
        poll_one_repo(host, canon, watch, &subs, &mut res).await;
    }
    schedule_next_cycle(host).await;
    Ok(res)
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

async fn build_watch_plan<H: Host + ?Sized>(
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

struct OpenFetch {
    prs: BTreeMap<u64, PrSnapshot>,
    prs_truncated: bool,
    issues: BTreeMap<u64, IssueSnapshot>,
    issues_truncated: bool,
}

async fn fetch_open_state<H: Host + ?Sized>(
    host: &H,
    owner: &str,
    name: &str,
) -> Result<OpenFetch, HostError> {
    let (prs, prs_truncated) = fetch_open_prs(host, owner, name).await?;
    let (issues, issues_truncated) = fetch_open_issues(host, owner, name).await?;
    Ok(OpenFetch {
        prs,
        prs_truncated,
        issues,
        issues_truncated,
    })
}

async fn poll_one_repo<H: Host + ?Sized>(
    host: &H,
    canon: &str,
    watch: &RepoWatch,
    subs: &[SubscriptionRecord],
    res: &mut PollGithubRes,
) {
    let Some((owner, name)) = split_repo(&watch.display_repo) else {
        return;
    };
    let mut fetched = match fetch_open_state(host, owner, name).await {
        Ok(state) => state,
        Err(err) => {
            host.log("warn", &format!("github poll failed for {}: {}", watch.display_repo, err.message));
            res.errors += 1;
            return;
        }
    };
    res.repos_polled += 1;
    let Ok(prev) = store::get_github_snap(host, canon).await else {
        res.errors += 1;
        return;
    };
    let Some(prev) = prev else {
        seed_repo_snapshot(host, canon, fetched, res).await;
        return;
    };
    let events = match compute_events(
        host,
        (owner, name, &watch.display_repo),
        &prev,
        (&mut fetched.prs, fetched.prs_truncated),
        (&mut fetched.issues, fetched.issues_truncated),
    )
    .await
    {
        Ok(list) => list,
        Err(err) => {
            host.log("warn", &format!("github diff resolution failed for {canon}: {}", err.message));
            res.errors += 1;
            return;
        }
    };
    if let Err(err) = deliver_repo_events(host, watch, subs, &events).await {
        host.log("warn", &format!("github event delivery failed for {canon}: {}", err.message));
        res.errors += 1;
        return;
    }
    let next = GithubRepoSnapshot {
        prs: fetched.prs,
        issues: fetched.issues,
    };
    if store::put_github_snap(host, canon, &next).await.is_err() {
        res.errors += 1;
        return;
    }
    res.events_emitted += events.len();
}

async fn seed_repo_snapshot<H: Host + ?Sized>(
    host: &H,
    canon: &str,
    fetched: OpenFetch,
    res: &mut PollGithubRes,
) {
    let seed = GithubRepoSnapshot {
        prs: fetched.prs,
        issues: fetched.issues,
    };
    if store::put_github_snap(host, canon, &seed).await.is_ok() {
        res.seeded += 1;
    } else {
        res.errors += 1;
    }
}

async fn fetch_open_prs<H: Host + ?Sized>(
    host: &H,
    owner: &str,
    repo: &str,
) -> Result<(BTreeMap<u64, PrSnapshot>, bool), HostError> {
    let mut out = BTreeMap::new();
    for page in 1..=MAX_POLL_PAGES {
        let req = json!({
            "owner": owner,
            "repo": repo,
            "state": "open",
            "per_page": PER_PAGE,
            "page": page,
        });
        let raw: Value = call_json(host, services::GITHUB, "list_prs", &req).await?;
        parse_prs_into(&raw, &mut out);
        let has_more = raw.get("has_more").and_then(Value::as_bool).unwrap_or(false);
        if !has_more {
            return Ok((out, false));
        }
    }
    Ok((out, true))
}

async fn fetch_open_issues<H: Host + ?Sized>(
    host: &H,
    owner: &str,
    repo: &str,
) -> Result<(BTreeMap<u64, IssueSnapshot>, bool), HostError> {
    let mut out = BTreeMap::new();
    for page in 1..=MAX_POLL_PAGES {
        let req = json!({
            "owner": owner,
            "repo": repo,
            "state": "open",
            "per_page": PER_PAGE,
            "page": page,
        });
        let raw: Value = call_json(host, services::GITHUB, "list_issues", &req).await?;
        parse_issues_into(&raw, &mut out);
        let has_more = raw.get("has_more").and_then(Value::as_bool).unwrap_or(false);
        if !has_more {
            return Ok((out, false));
        }
    }
    Ok((out, true))
}

async fn compute_events<H: Host + ?Sized>(
    host: &H,
    repo_id: (&str, &str, &str),
    prev: &GithubRepoSnapshot,
    prs_state: (&mut BTreeMap<u64, PrSnapshot>, bool),
    issues_state: (&mut BTreeMap<u64, IssueSnapshot>, bool),
) -> Result<Vec<ObservedEvent>, HostError> {
    let (owner, name, display_repo) = repo_id;
    let (next_prs, prs_truncated) = prs_state;
    let (next_issues, issues_truncated) = issues_state;
    let mut events = diff_open_prs(display_repo, &prev.prs, next_prs);
    events.extend(
        resolve_missing_prs(host, owner, name, display_repo, (&prev.prs, next_prs, prs_truncated))
            .await?,
    );
    events.extend(diff_open_issues(display_repo, &prev.issues, next_issues));
    events.extend(
        resolve_missing_issues(
            host,
            owner,
            name,
            display_repo,
            (&prev.issues, next_issues, issues_truncated),
        )
        .await?,
    );
    Ok(events)
}

fn diff_open_prs(
    repo: &str,
    prev: &BTreeMap<u64, PrSnapshot>,
    next: &BTreeMap<u64, PrSnapshot>,
) -> Vec<ObservedEvent> {
    let mut events = Vec::new();
    for (num, cur) in next {
        match prev.get(num) {
            None => events.push(pr_event(repo, "pr.opened", cur)),
            Some(old) if pr_updated(old, cur) => events.push(pr_event(repo, "pr.updated", cur)),
            Some(_) => {}
        }
    }
    events
}

fn pr_updated(old: &PrSnapshot, cur: &PrSnapshot) -> bool {
    old.title != cur.title
        || old.draft != cur.draft
        || old.head != cur.head
        || old.head_sha != cur.head_sha
        || old.labels != cur.labels
}

async fn resolve_missing_prs<H: Host + ?Sized>(
    host: &H,
    owner: &str,
    name: &str,
    repo: &str,
    state: (&BTreeMap<u64, PrSnapshot>, &mut BTreeMap<u64, PrSnapshot>, bool),
) -> Result<Vec<ObservedEvent>, HostError> {
    let (prev, next, truncated) = state;
    let missing: Vec<PrSnapshot> = prev
        .iter()
        .filter(|(num, old)| old.state == "open" && !next.contains_key(num))
        .map(|(_, old)| old.clone())
        .collect();
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    if truncated {
        for old in missing {
            next.insert(old.number, old);
        }
        return Ok(Vec::new());
    }
    let closed_req = json!({
        "owner": owner,
        "repo": name,
        "state": "closed",
        "per_page": PER_PAGE,
        "page": 1,
    });
    let closed_raw: Value = call_json(host, services::GITHUB, "list_prs", &closed_req).await?;
    let mut closed = BTreeMap::new();
    parse_prs_into(&closed_raw, &mut closed);
    let mut events = Vec::new();
    for old in missing {
        let resolved = match closed.get(&old.number) {
            Some(found) => found.clone(),
            None => {
                let req = json!({ "owner": owner, "repo": name, "number": old.number });
                let raw: Value = call_json(host, services::GITHUB, "read_pr", &req).await?;
                parse_single_pr(&raw).unwrap_or(old.clone())
            }
        };
        if resolved.state == "open" {
            next.insert(resolved.number, resolved);
        } else if resolved.merged {
            events.push(pr_event(repo, "pr.merged", &resolved));
        } else {
            events.push(pr_event(repo, "pr.closed", &resolved));
        }
    }
    Ok(events)
}

fn diff_open_issues(
    repo: &str,
    prev: &BTreeMap<u64, IssueSnapshot>,
    next: &BTreeMap<u64, IssueSnapshot>,
) -> Vec<ObservedEvent> {
    let mut events = Vec::new();
    for (num, cur) in next {
        match prev.get(num) {
            None => events.push(issue_event(repo, "issue.opened", cur)),
            Some(old) if old.title != cur.title || old.labels != cur.labels => {
                events.push(issue_event(repo, "issue.updated", cur));
            }
            Some(_) => {}
        }
    }
    events
}

async fn resolve_missing_issues<H: Host + ?Sized>(
    host: &H,
    owner: &str,
    name: &str,
    repo: &str,
    state: (
        &BTreeMap<u64, IssueSnapshot>,
        &mut BTreeMap<u64, IssueSnapshot>,
        bool,
    ),
) -> Result<Vec<ObservedEvent>, HostError> {
    let (prev, next, truncated) = state;
    let missing: Vec<IssueSnapshot> = prev
        .iter()
        .filter(|(num, old)| old.state == "open" && !next.contains_key(num))
        .map(|(_, old)| old.clone())
        .collect();
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    if truncated {
        for old in missing {
            next.insert(old.number, old);
        }
        return Ok(Vec::new());
    }
    let closed_req = json!({
        "owner": owner,
        "repo": name,
        "state": "closed",
        "per_page": PER_PAGE,
        "page": 1,
    });
    let closed_raw: Value = call_json(host, services::GITHUB, "list_issues", &closed_req).await?;
    let mut closed = BTreeMap::new();
    parse_issues_into(&closed_raw, &mut closed);
    let mut events = Vec::new();
    for old in missing {
        if let Some(found) = closed.get(&old.number)
            && found.state == "closed"
        {
            events.push(issue_event(repo, "issue.closed", found));
        } else {
            next.insert(old.number, old);
        }
    }
    Ok(events)
}

async fn deliver_repo_events<H: Host + ?Sized>(
    host: &H,
    watch: &RepoWatch,
    subs: &[SubscriptionRecord],
    events: &[ObservedEvent],
) -> Result<(), HostError> {
    let now = host.now_ms();
    let mut delivered: BTreeSet<(String, String)> = BTreeSet::new();
    let mut roots: BTreeMap<String, Option<String>> = BTreeMap::new();
    for ev in events {
        for (room_id, &pr_events) in &watch.rooms {
            for sub in subs {
                if sub.scope == SubscriptionScope::Machine || sub.room_id != *room_id {
                    continue;
                }
                if sub_matches_observed(sub, ev) {
                    deliver_to_sub(host, sub, room_id, ev, (&mut delivered, now)).await?;
                }
            }
            if ev.is_pr && pr_events {
                deliver_pr_event_to_root(host, room_id, ev, &mut roots, &mut delivered).await?;
            }
        }
        if watch.machine {
            let fallback_room = watch.rooms.keys().next().map(String::as_str).unwrap_or("");
            for sub in subs {
                if sub.scope == SubscriptionScope::Machine && sub_matches_observed(sub, ev) {
                    deliver_to_sub(host, sub, fallback_room, ev, (&mut delivered, now)).await?;
                }
            }
        }
    }
    Ok(())
}

async fn deliver_pr_event_to_root<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    ev: &ObservedEvent,
    roots: &mut BTreeMap<String, Option<String>>,
    delivered: &mut BTreeSet<(String, String)>,
) -> Result<(), HostError> {
    if !roots.contains_key(room_id) {
        let root_id = load_tree(host, room_id).await.ok().and_then(|tree| {
            tree.nodes
                .values()
                .find(|n| n.parent_id.is_none())
                .map(|n| n.session_id.clone())
        });
        roots.insert(room_id.to_owned(), root_id);
    }
    let Some(root_id) = roots.get(room_id).and_then(Option::as_deref) else {
        return Ok(());
    };
    if !delivered.insert((root_id.to_owned(), ev.event_id.clone())) {
        return Ok(());
    }
    let text = format!("github event ({}): {}", ev.event_type, ev.summary);
    let dedupe = format!("{}:{root_id}", ev.event_id);
    try_deliver_notice(host, root_id, &text, true, Some(dedupe)).await
}

fn sub_matches_observed(sub: &SubscriptionRecord, ev: &ObservedEvent) -> bool {
    if !sub.is_enabled() || !sub.on.iter().any(|name| name == &ev.event_type) {
        return false;
    }
    let Ok(clauses) = parse_clauses(&sub.where_clauses) else {
        return false;
    };
    matches_where(&clauses, &ev.fields)
}

async fn deliver_to_sub<H: Host + ?Sized>(
    host: &H,
    sub: &SubscriptionRecord,
    room_id: &str,
    ev: &ObservedEvent,
    ctx: (&mut BTreeSet<(String, String)>, i64),
) -> Result<(), HostError> {
    let (delivered, now_ms) = ctx;
    if sub.every_ms > 0 {
        let mut buffer = store::get_digest(host, &sub.id).await?;
        buffer.entries.push(DigestEntry {
            event_type: ev.event_type.clone(),
            summary: ev.summary.clone(),
            payload: ev.payload.clone(),
            received_at_ms: now_ms,
        });
        return store::put_digest(host, &sub.id, &buffer).await;
    }
    if sub.deliver_service.is_some() {
        let body = json!({
            "event_id": ev.event_id,
            "type": ev.event_type,
            "summary": ev.summary,
            "payload": ev.payload,
        });
        try_call_deliver_event(host, sub, room_id, body).await?;
    } else if delivered.insert((sub.wake.clone(), ev.event_id.clone())) {
        let notice = format_event_notice(&sub.id, &ev.event_type, &ev.summary);
        let dedupe = format!("{}:{}", ev.event_id, sub.wake);
        try_deliver_notice(host, &sub.wake, &notice, true, Some(dedupe)).await?;
    }
    if let Some(mut stored) = store::get_sub(host, &sub.id).await? {
        stored.last_at_ms = now_ms;
        stored.updated_at_ms = now_ms;
        store::put_sub(host, &stored).await?;
    }
    emit_fired(
        host,
        json!({
            "subscription_id": sub.id,
            "room_id": room_id,
            "wake": sub.wake,
            "deliver_service": sub.deliver_service,
            "kind": ev.event_type,
            "late_by_ms": 0,
            "missed_slots": 0
        }),
    )
    .await;
    Ok(())
}

fn parse_prs_into(raw: &Value, out: &mut BTreeMap<u64, PrSnapshot>) {
    let Some(items) = raw.get("pull_requests").and_then(Value::as_array) else {
        return;
    };
    for item in items {
        if let Some(snap) = parse_single_pr(item) {
            out.insert(snap.number, snap);
        }
    }
}

fn parse_single_pr(item: &Value) -> Option<PrSnapshot> {
    let number = item.get("number").and_then(Value::as_u64).filter(|n| *n > 0)?;
    Some(PrSnapshot {
        number,
        title: str_field(item, "title"),
        state: str_field(item, "state").to_lowercase(),
        draft: item.get("draft").and_then(Value::as_bool).unwrap_or(false),
        merged: parse_merged(item),
        html_url: parse_url(item),
        head: parse_ref_field(item, "head"),
        head_sha: parse_head_sha(item),
        base: parse_ref_field(item, "base"),
        author: parse_author(item),
        labels: parse_labels(item),
    })
}

fn parse_issues_into(raw: &Value, out: &mut BTreeMap<u64, IssueSnapshot>) {
    let Some(items) = raw.get("issues").and_then(Value::as_array) else {
        return;
    };
    for item in items {
        let Some(number) = item.get("number").and_then(Value::as_u64).filter(|n| *n > 0) else {
            continue;
        };
        let snap = IssueSnapshot {
            number,
            title: str_field(item, "title"),
            state: str_field(item, "state").to_lowercase(),
            html_url: parse_url(item),
            author: parse_author(item),
            labels: parse_labels(item),
        };
        out.insert(number, snap);
    }
}

fn str_field(item: &Value, key: &str) -> String {
    item.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn parse_url(item: &Value) -> String {
    item.get("html_url")
        .or_else(|| item.get("url"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn parse_merged(item: &Value) -> bool {
    item.get("merged").and_then(Value::as_bool).unwrap_or(false)
        || item
            .get("merged_at")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
}

fn parse_ref_field(item: &Value, key: &str) -> String {
    let Some(field) = item.get(key) else {
        return String::new();
    };
    field
        .as_str()
        .or_else(|| field.get("ref").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

fn parse_head_sha(item: &Value) -> String {
    item.get("head_sha")
        .and_then(Value::as_str)
        .or_else(|| item.get("head").and_then(|h| h.get("sha")).and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

fn parse_author(item: &Value) -> String {
    item.get("author")
        .and_then(Value::as_str)
        .or_else(|| item.get("user").and_then(|u| u.get("login")).and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

fn parse_labels(item: &Value) -> Vec<String> {
    let Some(arr) = item.get("labels").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut labels: Vec<String> = arr
        .iter()
        .filter_map(|v| {
            v.as_str()
                .or_else(|| v.get("name").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .collect();
    labels.sort();
    labels.dedup();
    labels
}

fn pr_event(repo: &str, event_type: &str, pr: &PrSnapshot) -> ObservedEvent {
    let canon = repo.to_ascii_lowercase();
    let event_id = format!("gh:{canon}:pr:{}:{event_type}:{}", pr.number, pr.head_sha);
    let quoted = wrap_outside("github", &pr.author, &pr.title);
    ObservedEvent {
        event_id,
        event_type: event_type.to_owned(),
        fields: vec![EventFields {
            repo: repo.to_owned(),
            number: Some(pr.number),
            author: pr.author.clone(),
            actor: String::new(),
            labels: pr.labels.clone(),
            kind: "pr".to_owned(),
            service: String::new(),
            text: pr.title.clone(),
        }],
        summary: format!("{repo} PR #{}\n{quoted}", pr.number),
        payload: json!({
            "repo": repo,
            "number": pr.number,
            "title": pr.title,
            "state": pr.state,
            "draft": pr.draft,
            "merged": pr.merged,
            "html_url": pr.html_url,
            "url": pr.html_url,
            "head": pr.head,
            "head_sha": pr.head_sha,
            "base": pr.base,
            "author": pr.author,
            "labels": pr.labels,
        }),
        is_pr: true,
    }
}

fn issue_event(repo: &str, event_type: &str, issue: &IssueSnapshot) -> ObservedEvent {
    let canon = repo.to_ascii_lowercase();
    let event_id = format!("gh:{canon}:issue:{}:{event_type}:{}", issue.number, issue.state);
    let quoted = wrap_outside("github", &issue.author, &issue.title);
    ObservedEvent {
        event_id,
        event_type: event_type.to_owned(),
        fields: vec![EventFields {
            repo: repo.to_owned(),
            number: Some(issue.number),
            author: issue.author.clone(),
            actor: String::new(),
            labels: issue.labels.clone(),
            kind: "issue".to_owned(),
            service: String::new(),
            text: issue.title.clone(),
        }],
        summary: format!("{repo} issue #{}\n{quoted}", issue.number),
        payload: json!({
            "repo": repo,
            "number": issue.number,
            "title": issue.title,
            "state": issue.state,
            "html_url": issue.html_url,
            "url": issue.html_url,
            "author": issue.author,
            "labels": issue.labels,
        }),
        is_pr: false,
    }
}
