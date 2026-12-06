use std::collections::BTreeMap;

use dyna_room::render::wrap_outside;
use dyna_room::repo::split_repo;
use nacho_contracts::services;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::github_deliver::{PlannedDestination, plan_destinations_for_tx};
use crate::github_poll::RepoWatch;
use crate::host::{Host, HostError, call_json};
use crate::models::{EventFields, SubscriptionRecord};
use crate::store;

const MAX_OPEN_PAGES: u32 = 20;
const MAX_TRUNCATED_POINT_READS: usize = 20;
const PER_PAGE: u32 = 100;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct GithubRepoSnapshot {
    #[serde(default = "default_true")]
    pub seeded: bool,
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub prs: BTreeMap<u64, PrSnapshot>,
    #[serde(default)]
    pub issues: BTreeMap<u64, IssueSnapshot>,
}

impl Default for GithubRepoSnapshot {
    fn default() -> Self {
        Self {
            seeded: true,
            seq: 0,
            prs: BTreeMap::new(),
            issues: BTreeMap::new(),
        }
    }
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
    #[serde(default)]
    pub updated_at: String,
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
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ObservedTransition {
    pub id: String,
    pub canon_repo: String,
    pub repo: String,
    pub event_type: String,
    pub fields: Vec<EventFields>,
    pub summary: String,
    pub payload: Value,
    pub is_pr: bool,
    #[serde(default)]
    pub destinations: Vec<PlannedDestination>,
}

pub(crate) struct ObserveOutcome {
    pub seeded: bool,
}

struct OpenFetch {
    prs: BTreeMap<u64, PrSnapshot>,
    prs_truncated: bool,
    issues: BTreeMap<u64, IssueSnapshot>,
    issues_truncated: bool,
}

pub(crate) async fn observe_repo<H: Host + ?Sized>(
    host: &H,
    canon: &str,
    watch: &RepoWatch,
    subs: &[SubscriptionRecord],
) -> Result<ObserveOutcome, HostError> {
    let display_repo = &watch.display_repo;
    let Some((owner, name)) = split_repo(display_repo) else {
        return Ok(ObserveOutcome { seeded: false });
    };
    let mut fetched = fetch_open_state(host, owner, name).await?;
    let prev = store::get_github_snap(host, canon).await?;
    let Some(prev) = prev else {
        let durable_seq = store::get_github_seq(host, canon).await?;
        let seed = GithubRepoSnapshot {
            seeded: true,
            seq: durable_seq,
            prs: fetched.prs,
            issues: fetched.issues,
        };
        store::put_github_snap(host, canon, &seed).await?;
        return Ok(ObserveOutcome { seeded: true });
    };
    let start_seq = store::get_github_seq(host, canon).await?.max(prev.seq);
    let mut seq = start_seq;
    let mut transitions = compute_transitions(
        host,
        (owner, name, display_repo),
        (&prev, &mut seq),
        (&mut fetched.prs, fetched.prs_truncated),
        (&mut fetched.issues, fetched.issues_truncated),
    )
    .await?;
    let mut roots = BTreeMap::new();
    for tx in &mut transitions {
        tx.destinations = plan_destinations_for_tx(host, tx, watch, subs, &mut roots).await?;
    }
    if seq > start_seq {
        store::put_github_seq(host, canon, seq).await?;
    }
    for tx in &transitions {
        if !tx.destinations.is_empty() {
            store::put_github_transition(host, tx).await?;
        }
    }
    let next = GithubRepoSnapshot {
        seeded: true,
        seq,
        prs: fetched.prs,
        issues: fetched.issues,
    };
    store::put_github_snap(host, canon, &next).await?;
    Ok(ObserveOutcome { seeded: false })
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

async fn fetch_open_prs<H: Host + ?Sized>(
    host: &H,
    owner: &str,
    repo: &str,
) -> Result<(BTreeMap<u64, PrSnapshot>, bool), HostError> {
    let mut out = BTreeMap::new();
    for page in 1..=MAX_OPEN_PAGES {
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
    for page in 1..=MAX_OPEN_PAGES {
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

async fn compute_transitions<H: Host + ?Sized>(
    host: &H,
    repo_id: (&str, &str, &str),
    prev_state: (&GithubRepoSnapshot, &mut u64),
    prs_state: (&mut BTreeMap<u64, PrSnapshot>, bool),
    issues_state: (&mut BTreeMap<u64, IssueSnapshot>, bool),
) -> Result<Vec<ObservedTransition>, HostError> {
    let (owner, name, display_repo) = repo_id;
    let (prev, seq) = prev_state;
    let (next_prs, prs_truncated) = prs_state;
    let (next_issues, issues_truncated) = issues_state;
    let mut out = Vec::new();
    if prev.seeded {
        out.extend(diff_open_prs(display_repo, &prev.prs, next_prs, seq));
    }
    out.extend(
        resolve_missing_prs(
            host,
            (owner, name, display_repo),
            (&prev.prs, next_prs, prs_truncated),
            seq,
        )
        .await?,
    );
    if prev.seeded {
        out.extend(diff_open_issues(display_repo, &prev.issues, next_issues, seq));
    }
    out.extend(
        resolve_missing_issues(
            host,
            (owner, name, display_repo),
            (&prev.issues, next_issues, issues_truncated),
            seq,
        )
        .await?,
    );
    Ok(out)
}

fn diff_open_prs(
    repo: &str,
    prev: &BTreeMap<u64, PrSnapshot>,
    next: &BTreeMap<u64, PrSnapshot>,
    seq: &mut u64,
) -> Vec<ObservedTransition> {
    let mut events = Vec::new();
    for (num, cur) in next {
        match prev.get(num) {
            None => events.push(pr_transition(repo, "pr.opened", cur, seq)),
            Some(old) if pr_updated(old, cur) => {
                events.push(pr_transition(repo, "pr.updated", cur, seq));
            }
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
    repo_id: (&str, &str, &str),
    state: (&BTreeMap<u64, PrSnapshot>, &mut BTreeMap<u64, PrSnapshot>, bool),
    seq: &mut u64,
) -> Result<Vec<ObservedTransition>, HostError> {
    let (owner, name, repo) = repo_id;
    let (prev, next, truncated) = state;
    let missing: Vec<PrSnapshot> = prev
        .iter()
        .filter(|(num, old)| old.state == "open" && !next.contains_key(num))
        .map(|(_, old)| old.clone())
        .collect();
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    let mut closed = BTreeMap::new();
    let to_check = if truncated {
        let split = missing.len().min(MAX_TRUNCATED_POINT_READS);
        for old in &missing[split..] {
            next.insert(old.number, old.clone());
        }
        &missing[..split]
    } else {
        let closed_req = json!({
            "owner": owner,
            "repo": name,
            "state": "closed",
            "per_page": PER_PAGE,
            "page": 1,
        });
        let closed_raw: Value = call_json(host, services::GITHUB, "list_prs", &closed_req).await?;
        parse_prs_into(&closed_raw, &mut closed);
        &missing[..]
    };
    let mut events = Vec::new();
    for old in to_check {
        let resolved = match closed.get(&old.number) {
            Some(found) => found.clone(),
            None => {
                let req = json!({ "owner": owner, "repo": name, "number": old.number });
                let raw: Value = call_json(host, services::GITHUB, "read_pr", &req).await?;
                parse_single_pr(&raw).unwrap_or_else(|| old.clone())
            }
        };
        if resolved.state == "open" {
            next.insert(resolved.number, resolved);
        } else if resolved.merged {
            events.push(pr_transition(repo, "pr.merged", &resolved, seq));
        } else {
            events.push(pr_transition(repo, "pr.closed", &resolved, seq));
        }
    }
    Ok(events)
}

fn diff_open_issues(
    repo: &str,
    prev: &BTreeMap<u64, IssueSnapshot>,
    next: &BTreeMap<u64, IssueSnapshot>,
    seq: &mut u64,
) -> Vec<ObservedTransition> {
    let mut events = Vec::new();
    for (num, cur) in next {
        match prev.get(num) {
            None => events.push(issue_transition(repo, "issue.opened", cur, seq)),
            Some(old) if old.title != cur.title || old.labels != cur.labels => {
                events.push(issue_transition(repo, "issue.updated", cur, seq));
            }
            Some(_) => {}
        }
    }
    events
}

async fn resolve_missing_issues<H: Host + ?Sized>(
    host: &H,
    repo_id: (&str, &str, &str),
    state: (
        &BTreeMap<u64, IssueSnapshot>,
        &mut BTreeMap<u64, IssueSnapshot>,
        bool,
    ),
    seq: &mut u64,
) -> Result<Vec<ObservedTransition>, HostError> {
    let (owner, name, repo) = repo_id;
    let (prev, next, truncated) = state;
    let missing: Vec<IssueSnapshot> = prev
        .iter()
        .filter(|(num, old)| old.state == "open" && !next.contains_key(num))
        .map(|(_, old)| old.clone())
        .collect();
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    let to_check = if truncated {
        let split = missing.len().min(MAX_TRUNCATED_POINT_READS);
        for old in &missing[split..] {
            next.insert(old.number, old.clone());
        }
        &missing[..split]
    } else {
        &missing[..]
    };
    let mut events = Vec::new();
    for old in to_check {
        let req = json!({ "owner": owner, "repo": name, "number": old.number });
        let raw: Value = call_json(host, services::GITHUB, "read_issue", &req).await?;
        let resolved = parse_single_issue(&raw).unwrap_or_else(|| old.clone());
        if resolved.state == "open" {
            next.insert(resolved.number, resolved);
        } else {
            events.push(issue_transition(repo, "issue.closed", &resolved, seq));
        }
    }
    Ok(events)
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
        updated_at: str_field(item, "updated_at"),
    })
}

fn parse_issues_into(raw: &Value, out: &mut BTreeMap<u64, IssueSnapshot>) {
    let Some(items) = raw.get("issues").and_then(Value::as_array) else {
        return;
    };
    for item in items {
        if let Some(snap) = parse_single_issue(item) {
            out.insert(snap.number, snap);
        }
    }
}

fn parse_single_issue(item: &Value) -> Option<IssueSnapshot> {
    let number = item.get("number").and_then(Value::as_u64).filter(|n| *n > 0)?;
    Some(IssueSnapshot {
        number,
        title: str_field(item, "title"),
        state: str_field(item, "state").to_lowercase(),
        html_url: parse_url(item),
        author: parse_author(item),
        labels: parse_labels(item),
        updated_at: str_field(item, "updated_at"),
    })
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

fn pr_transition(
    repo: &str,
    event_type: &str,
    pr: &PrSnapshot,
    seq: &mut u64,
) -> ObservedTransition {
    *seq = seq.saturating_add(1);
    let canon = repo.to_ascii_lowercase();
    let id = format!("s{:012}:{canon}:{event_type}:{}", *seq, pr.number);
    let quoted = wrap_outside("github", &pr.author, &pr.title);
    ObservedTransition {
        id,
        canon_repo: canon,
        repo: repo.to_owned(),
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
        destinations: Vec::new(),
    }
}

fn issue_transition(
    repo: &str,
    event_type: &str,
    issue: &IssueSnapshot,
    seq: &mut u64,
) -> ObservedTransition {
    *seq = seq.saturating_add(1);
    let canon = repo.to_ascii_lowercase();
    let id = format!("s{:012}:{canon}:{event_type}:{}", *seq, issue.number);
    let quoted = wrap_outside("github", &issue.author, &issue.title);
    ObservedTransition {
        id,
        canon_repo: canon,
        repo: repo.to_owned(),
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
        destinations: Vec::new(),
    }
}
