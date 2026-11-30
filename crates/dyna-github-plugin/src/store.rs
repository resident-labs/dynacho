use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use dyna_github_core::{
    BoxFuture, GitHubError, GitHubFeed, GitHubPass, HEADS_KEPT, IssueChange, IssueChanged,
    IssueState, ListedHead, PollStore, PrChange, PrChangeKind, PrChanged, PrState, RepoFeedsMap,
    RepoState, RoomPrWatch, TrackedIssue, TrackedPr, render_issue_changed, render_pr_changed,
};
use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::host::{Host, HostError, call_json, encode};
use crate::manifest::{
    KEY_BRANCHES, KEY_ISSUES, KEY_POLL_STATUS, KEY_PRS, KEY_REPOS, KEY_ROOM_WATCHES, NAMESPACE,
    feeds_key, heads_key, item_key,
};

pub(crate) const MAX_CAS_ATTEMPTS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RegisteredRepo {
    pub repo: String,
    pub room_id: String,
    pub registration: String,
    #[serde(default)]
    pub pr_events: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BranchGrant {
    pub repo: String,
    pub session_id: String,
    pub branch: String,
    #[serde(default)]
    pub recorded_at_ms: i64,
}

#[derive(Debug, Clone)]
pub(crate) enum PollEffect {
    ProgressHold {
        session_id: String,
        kind: String,
        repo: String,
        number: i64,
    },
    ReleaseHold {
        session_id: String,
        kind: String,
        repo: String,
        number: i64,
    },
    Notice {
        room_id: String,
        target_session_id: String,
        text: String,
    },
}

pub(crate) async fn get_versioned<H, T>(host: &H, key: &str) -> Result<(Option<T>, u64), HostError>
where
    H: Host + ?Sized,
    T: DeserializeOwned,
{
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    let value = res
        .value
        .map(|val| {
            serde_json::from_value(val)
                .map_err(|error| HostError::new("storage_decode", error.to_string()))
        })
        .transpose()?;
    Ok((value, res.version))
}

pub(crate) fn put_op<T: Serialize>(
    key: String,
    value: &T,
    expected_version: Option<u64>,
) -> Result<KvBatchOp, HostError> {
    Ok(KvBatchOp::Put {
        namespace: NAMESPACE.to_owned(),
        key,
        value: encode(value)?,
        expected_version,
    })
}

pub(crate) async fn cas_batch<H: Host + ?Sized>(
    host: &H,
    ops: Vec<KvBatchOp>,
) -> Result<bool, HostError> {
    let req = KvBatchReq { ops };
    let res: KvBatchRes = call_json(host, services::STORAGE, "kv_batch", &req).await?;
    Ok(res.applied)
}

pub(crate) fn cas_exhausted(op: &str) -> HostError {
    HostError::new(
        "cas_conflict",
        format!("dyna.github.{op} exceeded {MAX_CAS_ATTEMPTS} CAS retry attempts"),
    )
}

pub(crate) async fn load_prs<H: Host + ?Sized>(
    host: &H,
) -> Result<(BTreeMap<String, TrackedPr>, u64), HostError> {
    let (value, ver) = get_versioned(host, KEY_PRS).await?;
    Ok((value.unwrap_or_default(), ver))
}

pub(crate) async fn load_issues<H: Host + ?Sized>(
    host: &H,
) -> Result<(BTreeMap<String, TrackedIssue>, u64), HostError> {
    let (value, ver) = get_versioned(host, KEY_ISSUES).await?;
    Ok((value.unwrap_or_default(), ver))
}

pub(crate) async fn load_repos<H: Host + ?Sized>(
    host: &H,
) -> Result<(BTreeMap<String, RegisteredRepo>, u64), HostError> {
    let (value, ver) = get_versioned(host, KEY_REPOS).await?;
    Ok((value.unwrap_or_default(), ver))
}

pub(crate) async fn load_poll_status<H: Host + ?Sized>(
    host: &H,
) -> Result<(BTreeMap<String, String>, u64), HostError> {
    let (value, ver) = get_versioned(host, KEY_POLL_STATUS).await?;
    Ok((value.unwrap_or_default(), ver))
}

pub(crate) async fn load_branches<H: Host + ?Sized>(
    host: &H,
) -> Result<(Vec<BranchGrant>, u64), HostError> {
    let (value, ver) = get_versioned(host, KEY_BRANCHES).await?;
    Ok((value.unwrap_or_default(), ver))
}

pub(crate) async fn load_room_watches<H: Host + ?Sized>(
    host: &H,
) -> Result<(BTreeMap<String, Vec<RoomPrWatch>>, u64), HostError> {
    let (value, ver) = get_versioned(host, KEY_ROOM_WATCHES).await?;
    Ok((value.unwrap_or_default(), ver))
}

pub(crate) async fn load_feeds<H: Host + ?Sized>(
    host: &H,
    repo: &str,
) -> Result<(BTreeMap<String, GitHubFeed>, u64), HostError> {
    let (value, ver) = get_versioned(host, &feeds_key(repo)).await?;
    Ok((value.unwrap_or_default(), ver))
}

pub(crate) async fn load_head<H: Host + ?Sized>(
    host: &H,
    repo: &str,
) -> Result<(RepoState, u64), HostError> {
    let (value, ver) = get_versioned(host, &heads_key(repo)).await?;
    Ok((value.unwrap_or_default(), ver))
}

pub(crate) async fn save_poll_status<H: Host + ?Sized>(
    host: &H,
    repo: &str,
    status: &str,
) -> Result<(), HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut map, ver) = load_poll_status(host).await?;
        if status.is_empty() {
            map.remove(repo);
        } else {
            map.insert(repo.to_owned(), status.to_owned());
        }
        let op = put_op(KEY_POLL_STATUS.to_owned(), &map, Some(ver))?;
        if cas_batch(host, vec![op]).await? {
            return Ok(());
        }
    }
    Err(cas_exhausted("save_poll_status"))
}

pub(crate) struct PluginPollStore {
    host: Arc<dyn Host>,
    effects: Mutex<Vec<PollEffect>>,
    status_updates: Mutex<BTreeMap<String, String>>,
}

impl PluginPollStore {
    pub(crate) fn new(host: Arc<dyn Host>) -> Self {
        Self {
            host,
            effects: Mutex::new(Vec::new()),
            status_updates: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn take_effects(&self) -> Vec<PollEffect> {
        let mut guard = self.effects.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }

    pub(crate) fn take_status_updates(&self) -> BTreeMap<String, String> {
        let mut guard = self
            .status_updates
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }

    async fn apply_pass(&self, pass: GitHubPass, now_ms: i64) -> Result<(), GitHubError> {
        let (repos, _) = load_repos(self.host.as_ref())
            .await
            .map_err(storage_err)?;
        self.apply_feeds(&pass, &repos).await?;
        self.apply_heads(&pass, &repos, now_ms).await?;
        self.apply_room_watches(&pass, &repos, now_ms).await?;
        let pr_effects = self.apply_tracked_prs(&pass).await?;
        let issue_effects = self.apply_tracked_issues(&pass).await?;
        let mut guard = self.effects.lock().unwrap_or_else(|e| e.into_inner());
        guard.extend(pr_effects);
        guard.extend(issue_effects);
        Ok(())
    }

    async fn apply_feeds(
        &self,
        pass: &GitHubPass,
        repos: &BTreeMap<String, RegisteredRepo>,
    ) -> Result<(), GitHubError> {
        let mut grouped: BTreeMap<String, Vec<GitHubFeed>> = BTreeMap::new();
        for feed in &pass.feeds {
            if reg_matches(repos, pass, &feed.repo) {
                grouped
                    .entry(feed.repo.clone())
                    .or_default()
                    .push(feed.clone());
            }
        }
        for (repo, list) in grouped {
            let mut applied = false;
            for _ in 0..MAX_CAS_ATTEMPTS {
                let (mut map, ver) = load_feeds(self.host.as_ref(), &repo)
                    .await
                    .map_err(storage_err)?;
                for feed in &list {
                    map.insert(feed.feed.clone(), feed.clone());
                }
                let op = put_op(feeds_key(&repo), &map, Some(ver)).map_err(storage_err)?;
                if cas_batch(self.host.as_ref(), vec![op])
                    .await
                    .map_err(storage_err)?
                {
                    applied = true;
                    break;
                }
            }
            if !applied {
                return Err(storage_err(cas_exhausted("apply_feeds")));
            }
        }
        Ok(())
    }

    async fn apply_heads(
        &self,
        pass: &GitHubPass,
        repos: &BTreeMap<String, RegisteredRepo>,
        now_ms: i64,
    ) -> Result<(), GitHubError> {
        for head in &pass.heads {
            if !reg_matches(repos, pass, &head.repo) {
                continue;
            }
            let mut applied = false;
            for _ in 0..MAX_CAS_ATTEMPTS {
                let (mut state, ver) = load_head(self.host.as_ref(), &head.repo)
                    .await
                    .map_err(storage_err)?;
                let had_head = !state.head.is_empty();
                state.head = head.head.clone();
                if had_head {
                    state.unsettled.push(ListedHead {
                        sha: head.head.clone(),
                        seen_at_ms: now_ms,
                    });
                    if state.unsettled.len() > HEADS_KEPT {
                        let drop_n = state.unsettled.len() - HEADS_KEPT;
                        state.unsettled.drain(0..drop_n);
                    }
                }
                let op = put_op(heads_key(&head.repo), &state, Some(ver)).map_err(storage_err)?;
                if cas_batch(self.host.as_ref(), vec![op])
                    .await
                    .map_err(storage_err)?
                {
                    applied = true;
                    break;
                }
            }
            if !applied {
                return Err(storage_err(cas_exhausted("apply_heads")));
            }
        }
        for ci in &pass.main_cis {
            self.clear_settled_head(&ci.repo, &ci.head).await?;
        }
        Ok(())
    }

    async fn clear_settled_head(&self, repo: &str, head: &str) -> Result<(), GitHubError> {
        for _ in 0..MAX_CAS_ATTEMPTS {
            let (mut state, ver) = load_head(self.host.as_ref(), repo)
                .await
                .map_err(storage_err)?;
            state.unsettled.retain(|h| h.sha != head);
            let op = put_op(heads_key(repo), &state, Some(ver)).map_err(storage_err)?;
            if cas_batch(self.host.as_ref(), vec![op])
                .await
                .map_err(storage_err)?
            {
                return Ok(());
            }
        }
        Err(storage_err(cas_exhausted("apply_main_cis")))
    }

    async fn apply_room_watches(
        &self,
        pass: &GitHubPass,
        repos: &BTreeMap<String, RegisteredRepo>,
        now_ms: i64,
    ) -> Result<(), GitHubError> {
        if pass.room_prs.is_empty() {
            return Ok(());
        }
        for _ in 0..MAX_CAS_ATTEMPTS {
            let (mut all, ver) = load_room_watches(self.host.as_ref())
                .await
                .map_err(storage_err)?;
            for rp in &pass.room_prs {
                if !reg_matches(repos, pass, &rp.repo) {
                    continue;
                }
                if let Some(watches) = all.get_mut(&rp.repo) {
                    for w in watches {
                        if w.room != rp.room {
                            continue;
                        }
                        if rp.census_complete && w.census_at == 0 {
                            w.census_at = now_ms;
                        }
                        for row in &rp.rows {
                            w.rows.insert(row.pr.number, row.clone());
                        }
                    }
                }
            }
            let op = put_op(KEY_ROOM_WATCHES.to_owned(), &all, Some(ver)).map_err(storage_err)?;
            if cas_batch(self.host.as_ref(), vec![op])
                .await
                .map_err(storage_err)?
            {
                return Ok(());
            }
        }
        Err(storage_err(cas_exhausted("apply_room_watches")))
    }

    async fn apply_tracked_prs(&self, pass: &GitHubPass) -> Result<Vec<PollEffect>, GitHubError> {
        if pass.prs.is_empty() {
            return Ok(Vec::new());
        }
        for _ in 0..MAX_CAS_ATTEMPTS {
            let (mut prs, ver) = load_prs(self.host.as_ref()).await.map_err(storage_err)?;
            let mut effects = Vec::new();
            let mut notices: BTreeMap<(String, String), Vec<PrChange>> = BTreeMap::new();
            for update in &pass.prs {
                let key = item_key(&update.pr.repo, update.pr.number);
                let Some(row) = prs.get_mut(&key) else {
                    continue;
                };
                row.pr = update.pr.clone();
                row.head_repo = update.head_repo.clone();
                row.ci_told = update.ci_told.clone();
                row.seen_reviews = update.seen_reviews;
                row.own_wake_at = update.own_wake_at;
                row.meta_wake_at = update.meta_wake_at;
                row.meta = update.meta.clone();
                row.baseline = false;
                if let Some(change) = &update.change {
                    collect_pr_effects(row, change, &mut effects, &mut notices);
                }
            }
            let op = put_op(KEY_PRS.to_owned(), &prs, Some(ver)).map_err(storage_err)?;
            if cas_batch(self.host.as_ref(), vec![op])
                .await
                .map_err(storage_err)?
            {
                for ((room_id, session_id), changes) in notices {
                    let text = render_pr_changed(&PrChanged {
                        changes,
                        issues: Vec::new(),
                    });
                    if !text.is_empty() {
                        effects.push(PollEffect::Notice {
                            room_id,
                            target_session_id: session_id,
                            text,
                        });
                    }
                }
                return Ok(effects);
            }
        }
        Err(storage_err(cas_exhausted("apply_tracked_prs")))
    }

    async fn apply_tracked_issues(&self, pass: &GitHubPass) -> Result<Vec<PollEffect>, GitHubError> {
        if pass.issues.is_empty() {
            return Ok(Vec::new());
        }
        for _ in 0..MAX_CAS_ATTEMPTS {
            let (mut issues, ver) = load_issues(self.host.as_ref())
                .await
                .map_err(storage_err)?;
            let mut effects = Vec::new();
            let mut notices: BTreeMap<(String, String), Vec<IssueChange>> = BTreeMap::new();
            for update in &pass.issues {
                let key = item_key(&update.issue.repo, update.issue.number);
                let Some(row) = issues.get_mut(&key) else {
                    continue;
                };
                row.issue = update.issue.clone();
                row.own_wake_at = update.own_wake_at;
                row.meta_wake_at = update.meta_wake_at;
                row.meta = update.meta.clone();
                row.baseline = false;
                if let Some(change) = &update.change {
                    collect_issue_effects(row, change, &mut effects, &mut notices);
                }
            }
            let op = put_op(KEY_ISSUES.to_owned(), &issues, Some(ver)).map_err(storage_err)?;
            if cas_batch(self.host.as_ref(), vec![op])
                .await
                .map_err(storage_err)?
            {
                for ((room_id, session_id), changes) in notices {
                    let text = render_issue_changed(&IssueChanged { changes });
                    if !text.is_empty() {
                        effects.push(PollEffect::Notice {
                            room_id,
                            target_session_id: session_id,
                            text,
                        });
                    }
                }
                return Ok(effects);
            }
        }
        Err(storage_err(cas_exhausted("apply_tracked_issues")))
    }
}

fn collect_pr_effects(
    row: &TrackedPr,
    change: &PrChange,
    effects: &mut Vec<PollEffect>,
    notices: &mut BTreeMap<(String, String), Vec<PrChange>>,
) {
    if !row.session_id.is_empty() {
        let closed = matches!(row.pr.state, PrState::Merged | PrState::Closed);
        if closed {
            effects.push(PollEffect::ReleaseHold {
                session_id: row.session_id.clone(),
                kind: "pr".to_owned(),
                repo: row.pr.repo.clone(),
                number: row.pr.number,
            });
        } else if !change.kinds.is_empty() {
            effects.push(PollEffect::ProgressHold {
                session_id: row.session_id.clone(),
                kind: "pr".to_owned(),
                repo: row.pr.repo.clone(),
                number: row.pr.number,
            });
        }
        let owner_wake = change
            .kinds
            .iter()
            .any(|k| *k != PrChangeKind::Pushed);
        if owner_wake {
            notices
                .entry((row.room_id.clone(), row.session_id.clone()))
                .or_default()
                .push(change.clone());
        }
    }
}

fn collect_issue_effects(
    row: &TrackedIssue,
    change: &IssueChange,
    effects: &mut Vec<PollEffect>,
    notices: &mut BTreeMap<(String, String), Vec<IssueChange>>,
) {
    if !row.session_id.is_empty() {
        if row.issue.state == IssueState::Closed {
            effects.push(PollEffect::ReleaseHold {
                session_id: row.session_id.clone(),
                kind: "issue".to_owned(),
                repo: row.issue.repo.clone(),
                number: row.issue.number,
            });
        } else if !change.kinds.is_empty() {
            effects.push(PollEffect::ProgressHold {
                session_id: row.session_id.clone(),
                kind: "issue".to_owned(),
                repo: row.issue.repo.clone(),
                number: row.issue.number,
            });
        }
        if !change.kinds.is_empty() {
            notices
                .entry((row.room_id.clone(), row.session_id.clone()))
                .or_default()
                .push(change.clone());
        }
    }
}

fn reg_matches(repos: &BTreeMap<String, RegisteredRepo>, pass: &GitHubPass, repo: &str) -> bool {
    let Some(expected) = pass.registrations.get(repo) else {
        return true;
    };
    if expected.is_empty() {
        return true;
    }
    repos
        .get(repo)
        .is_some_and(|r| r.registration == *expected)
}

fn storage_err(err: HostError) -> GitHubError {
    GitHubError::Transport(format!("{}: {}", err.code, err.message))
}

pub(crate) struct SharedPollStore(pub(crate) Arc<PluginPollStore>);

impl PollStore for SharedPollStore {
    fn tracked_prs<'a>(&'a self) -> BoxFuture<'a, Result<Vec<TrackedPr>, GitHubError>> {
        Box::pin(async move {
            let (map, _) = load_prs(self.0.host.as_ref()).await.map_err(storage_err)?;
            Ok(map.into_values().collect())
        })
    }

    fn tracked_issues<'a>(&'a self) -> BoxFuture<'a, Result<Vec<TrackedIssue>, GitHubError>> {
        Box::pin(async move {
            let (map, _) = load_issues(self.0.host.as_ref()).await.map_err(storage_err)?;
            Ok(map.into_values().collect())
        })
    }

    fn repo_heads<'a>(
        &'a self,
        _now_ms: i64,
    ) -> BoxFuture<'a, Result<BTreeMap<String, RepoState>, GitHubError>> {
        Box::pin(async move {
            let (repos, _) = load_repos(self.0.host.as_ref()).await.map_err(storage_err)?;
            let mut out = BTreeMap::new();
            for (repo, reg) in repos {
                let (mut state, _) = load_head(self.0.host.as_ref(), &repo)
                    .await
                    .map_err(storage_err)?;
                state.registration = reg.registration;
                out.insert(repo, state);
            }
            Ok(out)
        })
    }

    fn github_feeds<'a>(&'a self) -> BoxFuture<'a, Result<RepoFeedsMap, GitHubError>> {
        Box::pin(async move {
            let (repos, _) = load_repos(self.0.host.as_ref()).await.map_err(storage_err)?;
            let (prs, _) = load_prs(self.0.host.as_ref()).await.map_err(storage_err)?;
            let (issues, _) = load_issues(self.0.host.as_ref()).await.map_err(storage_err)?;
            let mut names: Vec<String> = repos.keys().cloned().collect();
            for pr in prs.values() {
                if !names.contains(&pr.pr.repo) {
                    names.push(pr.pr.repo.clone());
                }
            }
            for issue in issues.values() {
                if !names.contains(&issue.issue.repo) {
                    names.push(issue.issue.repo.clone());
                }
            }
            let mut out = BTreeMap::new();
            for repo in names {
                let (feeds, _) = load_feeds(self.0.host.as_ref(), &repo)
                    .await
                    .map_err(storage_err)?;
                if !feeds.is_empty() {
                    out.insert(repo, feeds);
                }
            }
            Ok(out)
        })
    }

    fn room_pr_watches<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Vec<RoomPrWatch>, GitHubError>> {
        Box::pin(async move {
            let (all, _) = load_room_watches(self.0.host.as_ref())
                .await
                .map_err(storage_err)?;
            Ok(all.get(repo).cloned().unwrap_or_default())
        })
    }

    fn set_pr_poll_status(&self, repo: &str, _registration: &str, status: &str) -> bool {
        let mut guard = self
            .0
            .status_updates
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = guard.insert(repo.to_owned(), status.to_owned());
        prev.as_deref() != Some(status)
    }

    fn apply_pr_poll<'a>(
        &'a self,
        pass: GitHubPass,
        now_ms: i64,
    ) -> BoxFuture<'a, Result<(), GitHubError>> {
        Box::pin(async move { self.0.apply_pass(pass, now_ms).await })
    }
}
