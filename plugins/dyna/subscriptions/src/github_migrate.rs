use std::collections::{BTreeMap, BTreeSet};

use dyna_room::repo::valid_repo;
use serde::Deserialize;
use serde_json::json;

use crate::domain::TreeSnapshot;
use crate::github_observe::{GithubRepoSnapshot, IssueSnapshot, PrSnapshot};
use crate::host::{Gate, Host, HostError, call_json};
use crate::integrations::load_tree;
use crate::manifest::ROOMS_SERVICE;
use crate::models::{SubStatus, SubscriptionRecord, SubscriptionScope};
use crate::store::{self, NS_SUB_INDEX};

const LEGACY_GITHUB_NS: &str = "dyna.github";
const LEGACY_PRS_KEY: &str = "prs";
const LEGACY_ISSUES_KEY: &str = "issues";
const LEGACY_WATCHES_MIGRATED_KEY: &str = "migration:legacy_github_watches_v1";

#[derive(Deserialize)]
struct LegacyItemSummary {
    repo: String,
    number: i64,
    #[serde(default)]
    state: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    head: String,
    #[serde(default)]
    labels: Vec<String>,
}

#[derive(Deserialize)]
struct LegacyTrackedPr {
    pr: LegacyItemSummary,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    room_id: String,
}

#[derive(Deserialize)]
struct LegacyTrackedIssue {
    issue: LegacyItemSummary,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    room_id: String,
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

struct LegacyWatch {
    room_id: String,
    session_id: String,
    repo: String,
    number: u64,
    title: String,
    url: String,
    author: String,
    draft: bool,
    head: String,
    labels: Vec<String>,
    is_pr: bool,
}

pub(crate) async fn migrate_legacy_github_watches<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
) -> Result<usize, HostError> {
    if store::get_kv_raw::<_, bool>(host, NS_SUB_INDEX, LEGACY_WATCHES_MIGRATED_KEY)
        .await?
        .unwrap_or(false)
    {
        return Ok(0);
    }
    let watches = load_legacy_watches(host).await?;
    if watches.is_empty() {
        store::put_kv_raw(
            host,
            NS_SUB_INDEX,
            LEGACY_WATCHES_MIGRATED_KEY.to_owned(),
            &true,
        )
        .await?;
        return Ok(0);
    }
    let (created, seeded_watches) = create_watch_subscriptions(host, gate, watches).await?;
    seed_migrated_snapshots(host, &seeded_watches).await?;
    store::put_kv_raw(
        host,
        NS_SUB_INDEX,
        LEGACY_WATCHES_MIGRATED_KEY.to_owned(),
        &true,
    )
    .await?;
    Ok(created)
}

async fn load_legacy_watches<H: Host + ?Sized>(host: &H) -> Result<Vec<LegacyWatch>, HostError> {
    let mut out = Vec::new();
    if let Some(prs) = store::get_kv_raw::<_, BTreeMap<String, LegacyTrackedPr>>(
        host,
        LEGACY_GITHUB_NS,
        LEGACY_PRS_KEY,
    )
    .await?
    {
        for entry in prs.into_values() {
            push_legacy_watch(&mut out, entry.room_id, entry.session_id, entry.pr, true);
        }
    }
    if let Some(issues) = store::get_kv_raw::<_, BTreeMap<String, LegacyTrackedIssue>>(
        host,
        LEGACY_GITHUB_NS,
        LEGACY_ISSUES_KEY,
    )
    .await?
    {
        for entry in issues.into_values() {
            push_legacy_watch(&mut out, entry.room_id, entry.session_id, entry.issue, false);
        }
    }
    Ok(out)
}

fn push_legacy_watch(
    out: &mut Vec<LegacyWatch>,
    room_id: String,
    session_id: String,
    summary: LegacyItemSummary,
    is_pr: bool,
) {
    if !summary.state.eq_ignore_ascii_case("open") {
        return;
    }
    let Ok(number) = u64::try_from(summary.number) else {
        return;
    };
    if number == 0
        || room_id.trim().is_empty()
        || session_id.trim().is_empty()
        || !valid_repo(&summary.repo)
    {
        return;
    }
    out.push(LegacyWatch {
        room_id,
        session_id,
        repo: summary.repo,
        number,
        title: summary.title,
        url: summary.url,
        author: summary.author,
        draft: summary.draft,
        head: summary.head,
        labels: summary.labels,
        is_pr,
    });
}

async fn create_watch_subscriptions<H: Host + ?Sized>(
    host: &H,
    gate: &Gate,
    watches: Vec<LegacyWatch>,
) -> Result<(usize, Vec<LegacyWatch>), HostError> {
    let mut trees: BTreeMap<String, TreeSnapshot> = BTreeMap::new();
    let existing = store::list_subs(host).await?;
    let mut created_ids = Vec::new();
    let mut active_watches = Vec::new();
    let now = host.now_ms();
    let _hold = gate.hold().await;
    let mut counter = store::get_counter(host).await?;
    for watch in watches {
        if !session_exists(host, &mut trees, &watch.room_id, &watch.session_id).await? {
            continue;
        }
        let on = legacy_on(watch.is_pr);
        let clauses = vec![
            format!("repo={}", watch.repo),
            format!("number={}", watch.number),
        ];
        if !existing.iter().any(|s| matches_existing(s, &watch, &on, &clauses)) {
            let id = next_sub_id(host, &mut counter).await?;
            let record = build_migrated_sub(id.clone(), &watch, on, clauses, now);
            store::put_sub(host, &record).await?;
            created_ids.push(id);
        }
        active_watches.push(watch);
    }
    if !created_ids.is_empty() {
        store::put_counter(host, &counter).await?;
        for id in &created_ids {
            if store::get_sub(host, id).await?.is_none() {
                return Err(HostError::new(
                    "migration_verify",
                    format!("migrated subscription {id} missing on read-back"),
                ));
            }
        }
    }
    Ok((created_ids.len(), active_watches))
}

async fn seed_migrated_snapshots<H: Host + ?Sized>(
    host: &H,
    watches: &[LegacyWatch],
) -> Result<(), HostError> {
    if watches.is_empty() {
        return Ok(());
    }
    let allowed = load_authorized_room_repos(host).await?;
    let mut by_repo: BTreeMap<String, Vec<&LegacyWatch>> = BTreeMap::new();
    for w in watches {
        let canon = w.repo.to_ascii_lowercase();
        if allowed.contains(&(w.room_id.clone(), canon.clone())) {
            by_repo.entry(canon).or_default().push(w);
        }
    }
    for (canon, group) in by_repo {
        let mut snap = match store::get_github_snap(host, &canon).await? {
            Some(existing) => existing,
            None => GithubRepoSnapshot {
                seeded: false,
                pr_point_read_cursor: 0,
                issue_point_read_cursor: 0,
                prs: BTreeMap::new(),
                issues: BTreeMap::new(),
            },
        };
        let changed = merge_watches_into_snap(&mut snap, &group);
        if changed {
            store::put_github_snap(host, &canon, &snap).await?;
            if store::get_github_snap(host, &canon).await?.is_none() {
                return Err(HostError::new(
                    "migration_verify",
                    format!("migrated snapshot for {canon} missing on read-back"),
                ));
            }
        }
    }
    Ok(())
}

async fn load_authorized_room_repos<H: Host + ?Sized>(
    host: &H,
) -> Result<BTreeSet<(String, String)>, HostError> {
    let req = json!({ "room_id": "" });
    let res: RoomReposRes = call_json(host, ROOMS_SERVICE, "list_repos", &req).await?;
    Ok(res
        .repos
        .into_iter()
        .map(|r| (r.room_id, r.repo.to_ascii_lowercase()))
        .collect())
}

fn merge_watches_into_snap(snap: &mut GithubRepoSnapshot, group: &[&LegacyWatch]) -> bool {
    let mut changed = false;
    for w in group {
        if w.is_pr {
            if !snap.prs.contains_key(&w.number) {
                snap.prs.insert(
                    w.number,
                    PrSnapshot {
                        number: w.number,
                        title: w.title.clone(),
                        state: "open".to_owned(),
                        draft: w.draft,
                        merged: false,
                        html_url: w.url.clone(),
                        head: w.head.clone(),
                        head_sha: String::new(),
                        base: String::new(),
                        author: w.author.clone(),
                        labels: w.labels.clone(),
                        updated_at: String::new(),
                    },
                );
                changed = true;
            }
        } else if !snap.issues.contains_key(&w.number) {
            snap.issues.insert(
                w.number,
                IssueSnapshot {
                    number: w.number,
                    title: w.title.clone(),
                    state: "open".to_owned(),
                    html_url: w.url.clone(),
                    author: w.author.clone(),
                    labels: w.labels.clone(),
                    updated_at: String::new(),
                },
            );
            changed = true;
        }
    }
    changed
}

async fn session_exists<H: Host + ?Sized>(
    host: &H,
    trees: &mut BTreeMap<String, TreeSnapshot>,
    room_id: &str,
    session_id: &str,
) -> Result<bool, HostError> {
    if !trees.contains_key(room_id) {
        let tree = load_tree(host, room_id).await?;
        trees.insert(room_id.to_owned(), tree);
    }
    Ok(trees
        .get(room_id)
        .is_some_and(|tree| tree.is_open(session_id)))
}

fn legacy_on(is_pr: bool) -> Vec<String> {
    if is_pr {
        vec![
            "pr.updated".to_owned(),
            "pr.merged".to_owned(),
            "pr.closed".to_owned(),
        ]
    } else {
        vec!["issue.updated".to_owned(), "issue.closed".to_owned()]
    }
}

fn matches_existing(
    sub: &SubscriptionRecord,
    watch: &LegacyWatch,
    on: &[String],
    clauses: &[String],
) -> bool {
    sub.is_enabled()
        && sub.room_id == watch.room_id
        && sub.wake == watch.session_id
        && sub.on == on
        && sub.where_clauses == clauses
}

async fn next_sub_id<H: Host + ?Sized>(
    host: &H,
    counter: &mut crate::models::SubIndex,
) -> Result<String, HostError> {
    loop {
        counter.next_seq = counter.next_seq.saturating_add(1);
        let id = format!("sub_{}", counter.next_seq);
        if store::get_sub(host, &id).await?.is_none() {
            return Ok(id);
        }
    }
}

fn build_migrated_sub(
    id: String,
    watch: &LegacyWatch,
    on: Vec<String>,
    where_clauses: Vec<String>,
    now_ms: i64,
) -> SubscriptionRecord {
    SubscriptionRecord {
        id,
        scope: SubscriptionScope::Session,
        room_id: watch.room_id.clone(),
        session_id: watch.session_id.clone(),
        on,
        every: String::new(),
        every_ms: 0,
        where_clauses,
        wake: watch.session_id.clone(),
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
    }
}
