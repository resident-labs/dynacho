use std::collections::{BTreeMap, BTreeSet};
use std::collections::btree_map::Entry;

use dyna_room::repo::valid_repo;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::github_observe::{
    GithubRepoSnapshot, IssueSnapshot, PrSnapshot, parse_single_issue, parse_single_pr,
};
use crate::github_poll::rearm_github_timer;
use crate::host::{Gate, Host, HostError, call_json, decode};
use crate::integrations::load_tree;
use crate::manifest::ROOMS_SERVICE;
use crate::models::{SubStatus, SubscriptionRecord, SubscriptionScope};
use crate::store;

#[derive(Deserialize)]
struct GithubCreatedEvent {
    room_id: String,
    session_id: String,
    repo: String,
    kind: String,
    item: Value,
}

#[derive(Deserialize)]
struct RoomReposRes {
    #[serde(default)]
    repos: Vec<RoomRepoItem>,
}

#[derive(Deserialize)]
struct RoomRepoItem {
    repo: String,
}

enum CreatedItem {
    Pr(PrSnapshot),
    Issue(IssueSnapshot),
}

impl CreatedItem {
    fn number(&self) -> u64 {
        match self {
            Self::Pr(pr) => pr.number,
            Self::Issue(issue) => issue.number,
        }
    }

    fn events(&self) -> Vec<String> {
        match self {
            Self::Pr(_) => vec![
                "pr.updated".to_owned(),
                "pr.merged".to_owned(),
                "pr.closed".to_owned(),
            ],
            Self::Issue(_) => vec!["issue.updated".to_owned(), "issue.closed".to_owned()],
        }
    }
}

pub(crate) async fn handle_github_created<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    data: Value,
) {
    if let Err(err) = handle_inner(host, gate, data).await {
        host.log(
            "warn",
            &format!("github created watch skipped: {}", err.message),
        );
    }
}

async fn handle_inner<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    data: Value,
) -> Result<(), HostError> {
    let ev: GithubCreatedEvent = decode(data)?;
    let room_id = ev.room_id.trim();
    let session_id = ev.session_id.trim();
    let repo = ev.repo.trim();
    if room_id.is_empty() || session_id.is_empty() || !valid_repo(repo) {
        return Ok(());
    }
    let Some(item) = parse_created_item(&ev.kind, &ev.item) else {
        return Ok(());
    };
    let number = item.number();
    let on = item.events();
    let clauses = vec![format!("repo={repo}"), format!("number={number}")];
    let canon = repo.to_ascii_lowercase();
    let registered = {
        let _hold = gate.hold().await;
        let tree = load_tree(host, room_id).await?;
        if !tree.is_open(session_id) || !room_authorizes_repo(host, room_id, repo).await? {
            false
        } else {
            ensure_watch_sub(host, room_id, session_id, on, clauses).await?;
            seed_created_snapshot(host, &canon, item).await?;
            true
        }
    };
    if registered {
        rearm_github_timer(host, gate).await;
    }
    Ok(())
}

fn parse_created_item(kind: &str, item: &Value) -> Option<CreatedItem> {
    match kind {
        "pr" => {
            let mut pr = parse_single_pr(item)?;
            if pr.state.is_empty() {
                pr.state = "open".to_owned();
            }
            (pr.state == "open").then_some(CreatedItem::Pr(pr))
        }
        "issue" => {
            let mut issue = parse_single_issue(item)?;
            if issue.state.is_empty() {
                issue.state = "open".to_owned();
            }
            (issue.state == "open").then_some(CreatedItem::Issue(issue))
        }
        _ => None,
    }
}

async fn room_authorizes_repo<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    repo: &str,
) -> Result<bool, HostError> {
    let req = json!({ "room_id": room_id });
    let res: RoomReposRes = call_json(host, ROOMS_SERVICE, "list_repos", &req).await?;
    Ok(res
        .repos
        .iter()
        .any(|entry| entry.repo.eq_ignore_ascii_case(repo)))
}

async fn ensure_watch_sub<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    session_id: &str,
    on: Vec<String>,
    where_clauses: Vec<String>,
) -> Result<(), HostError> {
    let existing = store::list_subs(host).await?;
    let already_watched = existing.iter().any(|sub| {
        sub.is_enabled()
            && sub.scope == SubscriptionScope::Session
            && sub.room_id == room_id
            && sub.wake == session_id
            && sub.on == on
            && sub.where_clauses == where_clauses
    });
    if already_watched {
        return Ok(());
    }
    let mut counter = store::get_counter(host).await?;
    let id = store::next_sub_id(host, &mut counter).await?;
    let now_ms = host.now_ms();
    let record = SubscriptionRecord {
        id,
        scope: SubscriptionScope::Session,
        room_id: room_id.to_owned(),
        session_id: session_id.to_owned(),
        on,
        every: String::new(),
        every_ms: 0,
        where_clauses,
        wake: session_id.to_owned(),
        deliver_service: None,
        deliver_owner: String::new(),
        key: String::new(),
        parent: String::new(),
        latest: false,
        status: SubStatus::Enabled,
        is_default: false,
        due_at_ms: 0,
        last_at_ms: 0,
        missed_fires: 0,
        created_at_ms: now_ms,
        updated_at_ms: now_ms,
    };
    store::put_sub(host, &record).await?;
    let _ = store::put_counter(host, &counter).await;
    Ok(())
}

async fn seed_created_snapshot<H: Host + ?Sized>(
    host: &H,
    canon: &str,
    item: CreatedItem,
) -> Result<(), HostError> {
    let mut snap = match store::get_github_snap(host, canon).await? {
        Some(existing) => existing,
        None => GithubRepoSnapshot {
            seeded: false,
            pr_point_read_cursor: 0,
            issue_point_read_cursor: 0,
            prs: BTreeMap::new(),
            issues: BTreeMap::new(),
            unannounced_prs: BTreeSet::new(),
            unannounced_issues: BTreeSet::new(),
        },
    };
    let changed = match item {
        CreatedItem::Pr(pr) => match snap.prs.entry(pr.number) {
            Entry::Vacant(slot) => {
                let num = pr.number;
                slot.insert(pr);
                if snap.seeded {
                    snap.unannounced_prs.insert(num);
                }
                true
            }
            Entry::Occupied(_) => false,
        },
        CreatedItem::Issue(issue) => match snap.issues.entry(issue.number) {
            Entry::Vacant(slot) => {
                let num = issue.number;
                slot.insert(issue);
                if snap.seeded {
                    snap.unannounced_issues.insert(num);
                }
                true
            }
            Entry::Occupied(_) => false,
        },
    };
    if changed {
        store::put_github_snap(host, canon, &snap).await?;
    }
    Ok(())
}
