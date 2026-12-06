use std::collections::{BTreeMap, BTreeSet};

use nacho_contracts::services;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api;
use crate::host::{Gate, Host, HostError, call_json};
use crate::integrations::{cancel_github_poll_timer, schedule_github_poll_timer};
use crate::manifest::{GITHUB_POLL_INTERVAL_MS, ROOMS_SERVICE};
use crate::models::{DeliverEventReq, EventFields, SubscriptionRecord, SubscriptionScope};
use crate::store;
use crate::where_filter::{WhereKey, WhereOp, parse_clauses};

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
struct RoomsListRes {
    #[serde(default)]
    rooms: Vec<RoomItem>,
}

#[derive(Deserialize)]
struct RoomItem {
    id: String,
}

#[derive(Deserialize)]
struct RoomReposRes {
    #[serde(default)]
    repos: Vec<RoomRepoItem>,
}

#[derive(Deserialize)]
struct RoomRepoItem {
    repo: String,
    #[serde(default)]
    pr_events: bool,
}

pub(crate) async fn rearm_github_timer<H: Host + ?Sized>(host: &H) {
    let watched = watched_repos(host).await;
    if watched.is_empty() {
        cancel_github_poll_timer(host).await;
    } else {
        schedule_github_poll_timer(host, GITHUB_POLL_INTERVAL_MS).await;
    }
}

pub(crate) async fn poll_github<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
) -> Result<PollGithubRes, HostError> {
    let watched = watched_repos(host).await;
    if watched.is_empty() {
        cancel_github_poll_timer(host).await;
        return Ok(PollGithubRes::default());
    }
    let mut res = PollGithubRes::default();
    for (room_id, repo) in &watched {
        poll_one_repo(host, gate, room_id, repo, &mut res).await;
    }
    schedule_github_poll_timer(host, GITHUB_POLL_INTERVAL_MS).await;
    Ok(res)
}

async fn poll_one_repo<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    room_id: &str,
    repo: &str,
    res: &mut PollGithubRes,
) {
    let Some((owner, name)) = split_repo(repo) else {
        return;
    };
    let next = match fetch_repo_snapshot(host, owner, name).await {
        Ok(snap) => snap,
        Err(err) => {
            host.log(
                "warn",
                &format!("github poll failed for {repo} in {room_id}: {}", err.message),
            );
            res.errors += 1;
            return;
        }
    };
    res.repos_polled += 1;
    let prev = match store::get_github_snap(host, room_id, repo).await {
        Ok(snap) => snap,
        Err(err) => {
            host.log(
                "warn",
                &format!("failed to read github snapshot for {repo}: {}", err.message),
            );
            res.errors += 1;
            return;
        }
    };
    if let Err(err) = store::put_github_snap(host, room_id, repo, &next).await {
        host.log(
            "warn",
            &format!("failed to save github snapshot for {repo}: {}", err.message),
        );
        res.errors += 1;
        return;
    }
    let Some(prev) = prev else {
        res.seeded += 1;
        return;
    };
    let mut events = diff_prs(room_id, repo, &prev.prs, &next.prs);
    events.extend(diff_issues(room_id, repo, &prev.issues, &next.issues));
    for event in events {
        if api::handle_deliver_event(host, gate, event).await.is_ok() {
            res.events_emitted += 1;
        }
    }
}

async fn watched_repos<H: Host + ?Sized>(host: &H) -> BTreeSet<(String, String)> {
    let subs = store::list_subs(host).await.unwrap_or_default();
    let (any_machine, gh_rooms, mut targets) = collect_sub_watches(&subs);
    let Ok(rooms_res) = call_json::<_, _, RoomsListRes>(host, ROOMS_SERVICE, "list_rooms", &json!({})).await else {
        return targets;
    };
    for room in rooms_res.rooms {
        let req = json!({ "room_id": room.id });
        let Ok(repos_res) = call_json::<_, _, RoomReposRes>(host, ROOMS_SERVICE, "list_repos", &req).await else {
            continue;
        };
        let room_has_sub = any_machine || gh_rooms.contains(&room.id);
        for item in repos_res.repos {
            if (item.pr_events || room_has_sub) && split_repo(&item.repo).is_some() {
                targets.insert((room.id.clone(), item.repo));
            }
        }
    }
    targets
}

fn collect_sub_watches(
    subs: &[SubscriptionRecord],
) -> (bool, BTreeSet<String>, BTreeSet<(String, String)>) {
    let mut any_machine = false;
    let mut gh_rooms = BTreeSet::new();
    let mut explicit = BTreeSet::new();
    for sub in subs {
        if !sub_watches_github(sub) {
            continue;
        }
        if sub.scope == SubscriptionScope::Machine {
            any_machine = true;
            continue;
        }
        if !sub.room_id.is_empty() {
            gh_rooms.insert(sub.room_id.clone());
            collect_explicit_repos(sub, &mut explicit);
        }
    }
    (any_machine, gh_rooms, explicit)
}

fn collect_explicit_repos(sub: &SubscriptionRecord, out: &mut BTreeSet<(String, String)>) {
    let Ok(clauses) = parse_clauses(&sub.where_clauses) else {
        return;
    };
    for clause in clauses {
        if clause.key == WhereKey::Repo && clause.op == WhereOp::Eq {
            for val in clause.values {
                if split_repo(&val).is_some() {
                    out.insert((sub.room_id.clone(), val));
                }
            }
        }
    }
}

fn sub_watches_github(sub: &SubscriptionRecord) -> bool {
    sub.is_enabled()
        && sub
            .on
            .iter()
            .any(|ev| ev.starts_with("pr.") || ev.starts_with("issue."))
}

async fn fetch_repo_snapshot<H: Host + ?Sized>(
    host: &H,
    owner: &str,
    repo: &str,
) -> Result<GithubRepoSnapshot, HostError> {
    let req = json!({ "owner": owner, "repo": repo, "state": "all" });
    let prs_val: Value = call_json(host, services::GITHUB, "list_prs", &req).await?;
    let issues_val: Value = call_json(host, services::GITHUB, "list_issues", &req).await?;
    let prs = parse_prs(&prs_val);
    let issues = parse_issues(&issues_val);
    Ok(GithubRepoSnapshot { prs, issues })
}

fn parse_prs(raw: &Value) -> BTreeMap<u64, PrSnapshot> {
    let mut out = BTreeMap::new();
    let Some(items) = raw.get("pull_requests").and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        let Some(number) = item.get("number").and_then(Value::as_u64).filter(|n| *n > 0) else {
            continue;
        };
        let snap = PrSnapshot {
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
        };
        out.insert(number, snap);
    }
    out
}

fn parse_issues(raw: &Value) -> BTreeMap<u64, IssueSnapshot> {
    let mut out = BTreeMap::new();
    let Some(items) = raw.get("issues").and_then(Value::as_array) else {
        return out;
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
    out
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

fn diff_prs(
    room_id: &str,
    repo: &str,
    prev: &BTreeMap<u64, PrSnapshot>,
    next: &BTreeMap<u64, PrSnapshot>,
) -> Vec<DeliverEventReq> {
    let mut events = Vec::new();
    for (num, cur) in next {
        let kind = match prev.get(num) {
            None => classify_new_pr(cur),
            Some(old) => classify_changed_pr(old, cur),
        };
        if let Some(event_type) = kind {
            events.push(pr_event(room_id, repo, event_type, cur));
        }
    }
    for (num, old) in prev {
        if !next.contains_key(num) && old.state == "open" {
            let mut closed = old.clone();
            closed.state = "closed".to_owned();
            events.push(pr_event(room_id, repo, "pr.closed", &closed));
        }
    }
    events
}

fn classify_new_pr(cur: &PrSnapshot) -> Option<&'static str> {
    if cur.state == "open" {
        Some("pr.opened")
    } else if cur.merged {
        Some("pr.merged")
    } else {
        Some("pr.closed")
    }
}

fn classify_changed_pr(old: &PrSnapshot, cur: &PrSnapshot) -> Option<&'static str> {
    if old.state == "open" && cur.state == "closed" {
        return Some(if cur.merged { "pr.merged" } else { "pr.closed" });
    }
    if cur.state == "open" && (old.state != "open" || pr_updated(old, cur)) {
        return Some("pr.updated");
    }
    None
}

fn pr_updated(old: &PrSnapshot, cur: &PrSnapshot) -> bool {
    old.title != cur.title
        || old.draft != cur.draft
        || old.head != cur.head
        || old.head_sha != cur.head_sha
        || old.labels != cur.labels
}

fn diff_issues(
    room_id: &str,
    repo: &str,
    prev: &BTreeMap<u64, IssueSnapshot>,
    next: &BTreeMap<u64, IssueSnapshot>,
) -> Vec<DeliverEventReq> {
    let mut events = Vec::new();
    for (num, cur) in next {
        let kind = match prev.get(num) {
            None => Some(if cur.state == "open" {
                "issue.opened"
            } else {
                "issue.closed"
            }),
            Some(old) => classify_changed_issue(old, cur),
        };
        if let Some(event_type) = kind {
            events.push(issue_event(room_id, repo, event_type, cur));
        }
    }
    for (num, old) in prev {
        if !next.contains_key(num) && old.state == "open" {
            let mut closed = old.clone();
            closed.state = "closed".to_owned();
            events.push(issue_event(room_id, repo, "issue.closed", &closed));
        }
    }
    events
}

fn classify_changed_issue(old: &IssueSnapshot, cur: &IssueSnapshot) -> Option<&'static str> {
    if old.state == "open" && cur.state == "closed" {
        return Some("issue.closed");
    }
    if old.state != cur.state || old.title != cur.title || old.labels != cur.labels {
        return Some("issue.updated");
    }
    None
}

fn pr_event(room_id: &str, repo: &str, event_type: &str, pr: &PrSnapshot) -> DeliverEventReq {
    DeliverEventReq {
        room_id: room_id.to_owned(),
        event_type: event_type.to_owned(),
        fields: vec![EventFields {
            repo: repo.to_owned(),
            number: Some(pr.number),
            author: pr.author.clone(),
            actor: pr.author.clone(),
            labels: pr.labels.clone(),
            kind: "pr".to_owned(),
            service: String::new(),
            text: pr.title.clone(),
        }],
        summary: format!("{repo} PR #{}: {}", pr.number, pr.title),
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
    }
}

fn issue_event(
    room_id: &str,
    repo: &str,
    event_type: &str,
    issue: &IssueSnapshot,
) -> DeliverEventReq {
    DeliverEventReq {
        room_id: room_id.to_owned(),
        event_type: event_type.to_owned(),
        fields: vec![EventFields {
            repo: repo.to_owned(),
            number: Some(issue.number),
            author: issue.author.clone(),
            actor: issue.author.clone(),
            labels: issue.labels.clone(),
            kind: "issue".to_owned(),
            service: String::new(),
            text: issue.title.clone(),
        }],
        summary: format!("{repo} issue #{}: {}", issue.number, issue.title),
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
    }
}

fn split_repo(repo: &str) -> Option<(&str, &str)> {
    let (owner, name) = repo.split_once('/')?;
    if valid_repo_part(owner) && valid_repo_part(name) {
        Some((owner, name))
    } else {
        None
    }
}

fn valid_repo_part(part: &str) -> bool {
    if part.is_empty() || part == "." || part == ".." {
        return false;
    }
    part.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}
