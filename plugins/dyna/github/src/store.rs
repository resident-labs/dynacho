use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use dyna_github_core::{
    BoxFuture, GitHubError, GitHubFeed, GitHubPass, HEADS_KEPT, IssueChange, IssueChanged,
    IssueState, ListedHead, PollStore, PrChange, PrChangeKind, PrChanged, PrState, RepoFeedsMap,
    RepoState, RoomPrWatch, TrackedIssue, TrackedPr, render_issue_changed, render_pr_changed,
};
use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::host::{Host, HostError, call_json, call_void, encode};
use crate::manifest::{
    KEY_ISSUES, KEY_POLL_STATUS, KEY_PRS, KEY_REPOS, KEY_ROOM_WATCHES, NAMESPACE, feeds_key,
    heads_key, item_key,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RegisteredRepo {
    pub repo: String,
    pub room_id: String,
    pub registration: String,
    #[serde(default)]
    pub pr_events: bool,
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

pub(crate) async fn get_kv<H, T>(host: &H, key: &str) -> Result<Option<T>, HostError>
where
    H: Host + ?Sized,
    T: DeserializeOwned,
{
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    res.value
        .map(|val| {
            serde_json::from_value(val)
                .map_err(|error| HostError::new("storage_decode", error.to_string()))
        })
        .transpose()
}

pub(crate) async fn put_kv<H, T>(host: &H, key: &str, value: &T) -> Result<(), HostError>
where
    H: Host + ?Sized,
    T: Serialize,
{
    let req = KvPutReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
        value: encode(value)?,
    };
    call_void(host, services::STORAGE, "kv_put", &req).await
}

pub(crate) async fn delete_kv<H: Host + ?Sized>(host: &H, key: &str) -> Result<(), HostError> {
    let req = KvDeleteReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    call_void(host, services::STORAGE, "kv_delete", &req).await
}

pub(crate) async fn list_kv<H, T>(host: &H, prefix: &str) -> Result<Vec<(String, T)>, HostError>
where
    H: Host + ?Sized,
    T: DeserializeOwned,
{
    let req = KvListReq {
        namespace: NAMESPACE.to_owned(),
        prefix: prefix.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    let mut out = Vec::with_capacity(res.entries.len());
    for entry in res.entries {
        let parsed = serde_json::from_value(entry.value)
            .map_err(|error| HostError::new("storage_decode", error.to_string()))?;
        out.push((entry.key, parsed));
    }
    Ok(out)
}

pub(crate) async fn modify<H, T, R, F>(host: &H, key: &str, mutate: F) -> Result<R, HostError>
where
    H: Host + ?Sized,
    T: Default + Serialize + DeserializeOwned,
    F: FnOnce(&mut T) -> Result<R, HostError>,
{
    let _hold = host.gate().hold().await;
    let mut value: T = get_kv(host, key).await?.unwrap_or_default();
    let out = mutate(&mut value)?;
    put_kv(host, key, &value).await?;
    Ok(out)
}

async fn load<H, T>(host: &H, key: &str) -> Result<T, HostError>
where
    H: Host + ?Sized,
    T: Default + DeserializeOwned,
{
    Ok(get_kv(host, key).await?.unwrap_or_default())
}

pub(crate) async fn load_prs<H: Host + ?Sized>(
    host: &H,
) -> Result<BTreeMap<String, TrackedPr>, HostError> {
    load(host, KEY_PRS).await
}

pub(crate) async fn load_issues<H: Host + ?Sized>(
    host: &H,
) -> Result<BTreeMap<String, TrackedIssue>, HostError> {
    load(host, KEY_ISSUES).await
}

pub(crate) async fn load_repos<H: Host + ?Sized>(
    host: &H,
) -> Result<BTreeMap<String, RegisteredRepo>, HostError> {
    load(host, KEY_REPOS).await
}

pub(crate) async fn load_poll_status<H: Host + ?Sized>(
    host: &H,
) -> Result<BTreeMap<String, String>, HostError> {
    load(host, KEY_POLL_STATUS).await
}

pub(crate) async fn load_room_watches<H: Host + ?Sized>(
    host: &H,
) -> Result<BTreeMap<String, Vec<RoomPrWatch>>, HostError> {
    load(host, KEY_ROOM_WATCHES).await
}

pub(crate) async fn load_feeds<H: Host + ?Sized>(
    host: &H,
    repo: &str,
) -> Result<BTreeMap<String, GitHubFeed>, HostError> {
    load(host, &feeds_key(repo)).await
}

pub(crate) async fn load_head<H: Host + ?Sized>(
    host: &H,
    repo: &str,
) -> Result<RepoState, HostError> {
    load(host, &heads_key(repo)).await
}

pub(crate) async fn save_poll_status<H: Host + ?Sized>(
    host: &H,
    repo: &str,
    status: &str,
) -> Result<(), HostError> {
    modify(
        host,
        KEY_POLL_STATUS,
        |map: &mut BTreeMap<String, String>| {
            if status.is_empty() {
                map.remove(repo);
            } else {
                map.insert(repo.to_owned(), status.to_owned());
            }
            Ok(())
        },
    )
    .await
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
        let _hold = self.host.gate().hold().await;
        let repos = load_repos(self.host.as_ref())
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
            let mut map = load_feeds(self.host.as_ref(), &repo)
                .await
                .map_err(storage_err)?;
            for feed in &list {
                map.insert(feed.feed.clone(), feed.clone());
            }
            put_kv(self.host.as_ref(), &feeds_key(&repo), &map)
                .await
                .map_err(storage_err)?;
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
            let mut state = load_head(self.host.as_ref(), &head.repo)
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
            put_kv(self.host.as_ref(), &heads_key(&head.repo), &state)
                .await
                .map_err(storage_err)?;
        }
        for ci in &pass.main_cis {
            self.clear_settled_head(&ci.repo, &ci.head).await?;
        }
        Ok(())
    }

    async fn clear_settled_head(&self, repo: &str, head: &str) -> Result<(), GitHubError> {
        let mut state = load_head(self.host.as_ref(), repo)
            .await
            .map_err(storage_err)?;
        state.unsettled.retain(|h| h.sha != head);
        put_kv(self.host.as_ref(), &heads_key(repo), &state)
            .await
            .map_err(storage_err)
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
        let mut all = load_room_watches(self.host.as_ref())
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
        put_kv(self.host.as_ref(), KEY_ROOM_WATCHES, &all)
            .await
            .map_err(storage_err)
    }

    async fn apply_tracked_prs(&self, pass: &GitHubPass) -> Result<Vec<PollEffect>, GitHubError> {
        if pass.prs.is_empty() {
            return Ok(Vec::new());
        }
        let mut prs = load_prs(self.host.as_ref()).await.map_err(storage_err)?;
        let mut effects = Vec::new();
        let mut notices: BTreeMap<(String, String), Vec<PrChange>> = BTreeMap::new();
        for update in &pass.prs {
            let key = item_key(&update.pr.repo, update.pr.number);
            let Some(row) = prs.get_mut(&key) else {
                continue;
            };
            row.pr = update.pr.clone();
            row.head_repo = update.head_repo.clone();
            if !update.head_branch.is_empty() {
                row.head_branch = update.head_branch.clone();
            }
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
        put_kv(self.host.as_ref(), KEY_PRS, &prs)
            .await
            .map_err(storage_err)?;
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
        Ok(effects)
    }

    async fn apply_tracked_issues(&self, pass: &GitHubPass) -> Result<Vec<PollEffect>, GitHubError> {
        if pass.issues.is_empty() {
            return Ok(Vec::new());
        }
        let mut issues = load_issues(self.host.as_ref())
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
        put_kv(self.host.as_ref(), KEY_ISSUES, &issues)
            .await
            .map_err(storage_err)?;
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
        Ok(effects)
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
            let map = load_prs(self.0.host.as_ref()).await.map_err(storage_err)?;
            Ok(map.into_values().collect())
        })
    }

    fn tracked_issues<'a>(&'a self) -> BoxFuture<'a, Result<Vec<TrackedIssue>, GitHubError>> {
        Box::pin(async move {
            let map = load_issues(self.0.host.as_ref()).await.map_err(storage_err)?;
            Ok(map.into_values().collect())
        })
    }

    fn repo_heads<'a>(
        &'a self,
        _now_ms: i64,
    ) -> BoxFuture<'a, Result<BTreeMap<String, RepoState>, GitHubError>> {
        Box::pin(async move {
            let repos = load_repos(self.0.host.as_ref()).await.map_err(storage_err)?;
            let mut out = BTreeMap::new();
            for (repo, reg) in repos {
                let mut state = load_head(self.0.host.as_ref(), &repo)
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
            let repos = load_repos(self.0.host.as_ref()).await.map_err(storage_err)?;
            let prs = load_prs(self.0.host.as_ref()).await.map_err(storage_err)?;
            let issues = load_issues(self.0.host.as_ref()).await.map_err(storage_err)?;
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
                let feeds = load_feeds(self.0.host.as_ref(), &repo)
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
            let all = load_room_watches(self.0.host.as_ref())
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
