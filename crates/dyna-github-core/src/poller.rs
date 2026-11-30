use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use crate::client::{BoxFuture, GitHubClient, HttpTransport};
use crate::compare::{CompareContext, compare_issue, compare_pr, needs_read, reopens};
use crate::error::GitHubError;
use crate::feeds::Probe;
use crate::room_prs::{RoomPrsInput, poll_room_prs};
use crate::time::{CI_GRACE_MS, LOW_QUOTA_WAIT_MS};
use crate::types::{
    GitHubAction, GitHubFeed, GitHubItem, GitHubPass, HEADS_KEPT, IssueState, ListedHead, MainCI,
    Observed, PrCI, PrState, RepoHead, RepoState, RoomPrWatch, TrackedIssue, TrackedPr,
};

pub type RepoFeedsMap = BTreeMap<String, BTreeMap<String, GitHubFeed>>;
type GroupedTracked = (
    BTreeSet<String>,
    BTreeMap<String, Vec<TrackedPr>>,
    BTreeMap<String, Vec<TrackedIssue>>,
);

pub trait PollStore: Send + Sync {
    fn tracked_prs<'a>(&'a self) -> BoxFuture<'a, Result<Vec<TrackedPr>, GitHubError>>;

    fn tracked_issues<'a>(&'a self) -> BoxFuture<'a, Result<Vec<TrackedIssue>, GitHubError>>;

    fn repo_heads<'a>(
        &'a self,
        now_ms: i64,
    ) -> BoxFuture<'a, Result<BTreeMap<String, RepoState>, GitHubError>>;

    fn github_feeds<'a>(&'a self) -> BoxFuture<'a, Result<RepoFeedsMap, GitHubError>>;

    fn room_pr_watches<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Vec<RoomPrWatch>, GitHubError>>;

    fn set_pr_poll_status(&self, repo: &str, registration: &str, status: &str) -> bool;

    fn apply_pr_poll<'a>(
        &'a self,
        pass: GitHubPass,
        now_ms: i64,
    ) -> BoxFuture<'a, Result<(), GitHubError>>;
}

#[derive(Clone, Default)]
pub struct SharedPollerState(Arc<Mutex<PollerState>>);

impl SharedPollerState {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PollerState> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

pub struct Poller<S: PollStore, T: HttpTransport> {
    store: S,
    github: GitHubClient<T>,
    state: SharedPollerState,
}

#[derive(Default)]
struct PollerState {
    last: BTreeMap<String, i64>,
    registrations: BTreeMap<String, String>,
}

struct RepoPollInput<'a> {
    repo: &'a str,
    pulls: &'a [TrackedPr],
    issues: &'a [TrackedIssue],
    heads: &'a BTreeMap<String, RepoState>,
    feeds: &'a BTreeMap<String, GitHubFeed>,
}

impl<S: PollStore, T: HttpTransport> Poller<S, T> {
    pub fn new(store: S, github: GitHubClient<T>) -> Self {
        Self::with_state(store, github, SharedPollerState::new())
    }

    pub fn with_state(store: S, github: GitHubClient<T>, state: SharedPollerState) -> Self {
        Self {
            store,
            github,
            state,
        }
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    pub fn github(&self) -> &GitHubClient<T> {
        &self.github
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, PollerState> {
        self.state.lock()
    }

    fn due(&self, repos: &BTreeSet<String>) -> Vec<String> {
        let now_ms = self.github.now_ms();
        let (_, low) = self.github.low();
        let mut state = self.lock_state();
        let mut due = Vec::new();
        for repo in repos {
            let ready = match state.last.get(repo) {
                None => true,
                Some(&last) => !low || now_ms >= last.saturating_add(LOW_QUOTA_WAIT_MS),
            };
            if ready {
                due.push(repo.clone());
                state.last.insert(repo.clone(), now_ms);
            }
        }
        due
    }

    fn reconcile_registrations(
        &self,
        repos: &BTreeSet<String>,
        heads: &BTreeMap<String, RepoState>,
    ) {
        let stale: Vec<(String, String)> = {
            let state = self.lock_state();
            state
                .registrations
                .iter()
                .filter(|(repo, old)| {
                    let current = heads.get(*repo).map_or("", |h| h.registration.as_str());
                    !(repos.contains(*repo) && current == old.as_str())
                })
                .map(|(repo, old)| (repo.clone(), old.clone()))
                .collect()
        };
        for (repo, old) in stale {
            self.lock_state().last.remove(&repo);
            self.store.set_pr_poll_status(&repo, &old, "");
            self.github.forget_repo(&repo);
        }
        let mut next_regs = BTreeMap::new();
        for repo in repos {
            let reg = heads
                .get(repo)
                .map_or_else(String::new, |h| h.registration.clone());
            next_regs.insert(repo.clone(), reg);
        }
        self.lock_state().registrations = next_regs;
    }

    pub async fn pass(&self) -> Result<(), GitHubError> {
        let now_ms = self.github.now_ms();
        let pulls = self.store.tracked_prs().await?;
        let issues = self.store.tracked_issues().await?;
        let heads = self.store.repo_heads(now_ms).await?;
        let feeds = self.store.github_feeds().await?;
        let (repos, pulls_in, issues_in) = index_tracked(&heads, pulls, issues);
        self.reconcile_registrations(&repos, &heads);
        let due = self.due(&repos);
        if due.is_empty() {
            return Ok(());
        }
        if let Err(err) = self.github.load_viewer().await {
            if err.is_paused() {
                return Ok(());
            }
            return Err(err);
        }
        let mut pass = GitHubPass::default();
        let empty_feeds = BTreeMap::new();
        for repo in &due {
            let input = RepoPollInput {
                repo,
                pulls: pulls_in.get(repo).map_or(&[][..], Vec::as_slice),
                issues: issues_in.get(repo).map_or(&[][..], Vec::as_slice),
                heads: &heads,
                feeds: feeds.get(repo).unwrap_or(&empty_feeds),
            };
            let Ok(found) = self.repository(input).await else {
                continue;
            };
            let reg = heads
                .get(repo)
                .map_or_else(String::new, |h| h.registration.clone());
            pass.registrations.insert(repo.clone(), reg);
            merge_pass(&mut pass, found);
        }
        if is_pass_empty(&pass) {
            return Ok(());
        }
        self.store.apply_pr_poll(pass, self.github.now_ms()).await
    }

    async fn repository(&self, input: RepoPollInput<'_>) -> Result<GitHubPass, GitHubError> {
        let reg = input
            .heads
            .get(input.repo)
            .map_or("", |h| h.registration.as_str());
        let mut degraded = Vec::new();
        let result = self.repository_inner(&input, &mut degraded).await;
        record_poll_status(&self.store, input.repo, reg, &result, &degraded);
        result
    }

    async fn repository_inner(
        &self,
        input: &RepoPollInput<'_>,
        degraded: &mut Vec<String>,
    ) -> Result<GitHubPass, GitHubError> {
        let mut probe = self.github.probe(input.repo, input.feeds).await?;
        degraded.extend(probe.degraded.clone());
        let now_ms = self.github.now_ms();
        let viewer = self.github.viewer();
        let ctx = CompareContext {
            viewer: &viewer,
            now_ms,
        };
        let mut items = group_by_number(&probe.items);
        let mut observed = self
            .read_tracked_prs(input, &probe, &items, degraded)
            .await?;
        let mut pass = GitHubPass::default();
        compare_tracked_prs(input.pulls, &mut items, (&probe, &observed), ctx, &mut pass);
        self.compare_tracked_issues(input, (&mut items, &probe), degraded, &mut pass)
            .await?;
        collect_room_items(&probe.items, &items, &mut pass.items);
        self.poll_main_ci(input, &probe, degraded, &mut pass)
            .await?;
        let watches = self.store.room_pr_watches(input.repo).await?;
        let room_res = poll_room_prs(
            &self.github,
            RoomPrsInput {
                repo: input.repo,
                watches: &watches,
                feeds: input.feeds,
            },
            &mut probe,
            &mut observed,
        )
        .await?;
        degraded.extend(room_res.degraded);
        pass.room_prs = room_res.passes;
        pass.feeds = probe.feeds;
        Ok(pass)
    }

    async fn read_tracked_prs(
        &self,
        input: &RepoPollInput<'_>,
        probe: &Probe,
        items: &BTreeMap<i64, Vec<GitHubItem>>,
        degraded: &mut Vec<String>,
    ) -> Result<BTreeMap<i64, Observed>, GitHubError> {
        let now_ms = self.github.now_ms();
        let mut numbers = Vec::new();
        for row in input.pulls {
            let item_list = items.get(&row.pr.number).map_or(&[][..], Vec::as_slice);
            let watched = row.pr.state == PrState::Open || reopens(item_list);
            let touched = probe.seen.contains_key(&row.pr.number)
                || !item_list.is_empty()
                || probe.moved
                || probe.resync
                || row.baseline
                || needs_read(row, now_ms);
            if watched && touched {
                numbers.push(row.pr.number);
            }
        }
        match self.github.read(input.repo, &numbers).await {
            Ok(obs) => Ok(obs),
            Err(err) if probe.gap_from_ms == 0 || err.is_cancelled() => Err(err),
            Err(err) => {
                degraded.push(format!("tracked PR details: {err}"));
                Ok(BTreeMap::new())
            }
        }
    }

    async fn compare_tracked_issues(
        &self,
        input: &RepoPollInput<'_>,
        state: (&mut BTreeMap<i64, Vec<GitHubItem>>, &Probe),
        degraded: &mut Vec<String>,
        pass: &mut GitHubPass,
    ) -> Result<(), GitHubError> {
        let (items, probe) = state;
        let viewer = self.github.viewer();
        let ctx = CompareContext {
            viewer: &viewer,
            now_ms: self.github.now_ms(),
        };
        for row in input.issues {
            let item_list = items.get(&row.issue.number).cloned().unwrap_or_default();
            if !(row.issue.state == IssueState::Open || reopens(&item_list)) {
                continue;
            }
            let mut listed = probe.seen.get(&row.issue.number).cloned();
            let mut state = None;
            if probe.resync {
                match self.github.issue(input.repo, row.issue.number).await {
                    Ok((_, item)) => {
                        state = IssueState::from_rest(&item.state);
                        listed = Some(item);
                    }
                    Err(err) if err.is_not_found() => {}
                    Err(err) if probe.gap_from_ms == 0 || err.is_cancelled() => return Err(err),
                    Err(err) => degraded.push(format!("tracked issue recovery: {err}")),
                }
            }
            let (update, changed) =
                compare_issue(row, &item_list, listed.as_ref(), state, ctx);
            if changed {
                pass.issues.push(update);
            }
            items.remove(&row.issue.number);
        }
        Ok(())
    }

    async fn poll_main_ci(
        &self,
        input: &RepoPollInput<'_>,
        probe: &Probe,
        degraded: &mut Vec<String>,
        pass: &mut GitHubPass,
    ) -> Result<(), GitHubError> {
        let Some(stored) = input.heads.get(input.repo) else {
            return Ok(());
        };
        let now_ms = self.github.now_ms();
        if !probe.main.is_empty() && probe.main != stored.head {
            pass.heads.push(RepoHead {
                repo: input.repo.to_string(),
                head: probe.main.clone(),
            });
        }
        let mut unsettled = stored.unsettled.clone();
        if !probe.main.is_empty() && probe.main != stored.head {
            unsettled.push(ListedHead {
                sha: probe.main.clone(),
                seen_at_ms: now_ms,
            });
            if unsettled.len() > HEADS_KEPT {
                unsettled.drain(0..unsettled.len() - HEADS_KEPT);
            }
        }
        if stored.head.is_empty() || probe.branch.is_empty() || unsettled.is_empty() {
            return Ok(());
        }
        let shas: Vec<String> = unsettled.iter().map(|h| h.sha.clone()).collect();
        let reads = match self.github.commits_ci(input.repo, &shas).await {
            Ok(reads) => reads,
            Err(err) if probe.gap_from_ms == 0 || err.is_cancelled() => return Err(err),
            Err(err) => {
                degraded.push(format!("default branch checks: {err}"));
                return Ok(());
            }
        };
        for head in &unsettled {
            let Some(ci) = reads.get(&head.sha) else {
                continue;
            };
            let settled = matches!(ci.result, PrCI::Success | PrCI::Failure | PrCI::Cancelled)
                || (ci.result == PrCI::None
                    && now_ms >= head.seen_at_ms.saturating_add(CI_GRACE_MS));
            if settled {
                pass.main_cis.push(MainCI {
                    repo: input.repo.to_string(),
                    branch: probe.branch.clone(),
                    head: head.sha.clone(),
                    result: ci.result,
                    runs: ci.runs.clone(),
                    runs_truncated: ci.truncated,
                });
            }
        }
        Ok(())
    }
}

fn collect_room_items(
    probe_items: &[GitHubItem],
    remaining: &BTreeMap<i64, Vec<GitHubItem>>,
    out: &mut Vec<GitHubItem>,
) {
    for item in probe_items {
        let untracked = remaining.contains_key(&item.number);
        let forward_event = item.is_room_event()
            && !matches!(
                item.action,
                GitHubAction::Opened | GitHubAction::Merged | GitHubAction::Closed
            );
        if untracked || forward_event {
            out.push(item.clone());
        }
    }
}

fn compare_tracked_prs(
    pulls: &[TrackedPr],
    items: &mut BTreeMap<i64, Vec<GitHubItem>>,
    snapshots: (&Probe, &BTreeMap<i64, Observed>),
    ctx: CompareContext<'_>,
    pass: &mut GitHubPass,
) {
    let (probe, observed) = snapshots;
    for row in pulls {
        let item_list = items.get(&row.pr.number).cloned().unwrap_or_default();
        if !(row.pr.state == PrState::Open || reopens(&item_list)) {
            continue;
        }
        let (update, changed) = compare_pr(
            row,
            &item_list,
            probe.seen.get(&row.pr.number),
            observed.get(&row.pr.number),
            ctx,
        );
        if changed {
            pass.prs.push(update);
        }
        items.remove(&row.pr.number);
    }
}

fn record_poll_status<S: PollStore>(
    store: &S,
    repo: &str,
    registration: &str,
    result: &Result<GitHubPass, GitHubError>,
    degraded: &[String],
) {
    if let Err(err) = result {
        if err.is_cancelled() || err.is_paused() {
            return;
        }
        store.set_pr_poll_status(repo, registration, &format!("stalled: {err}"));
    } else if !degraded.is_empty() {
        let joined = degraded.join("; ").replace('\n', "; ");
        store.set_pr_poll_status(repo, registration, &format!("degraded: {joined}"));
    } else {
        store.set_pr_poll_status(repo, registration, "");
    }
}

fn index_tracked(
    heads: &BTreeMap<String, RepoState>,
    pulls: Vec<TrackedPr>,
    issues: Vec<TrackedIssue>,
) -> GroupedTracked {
    let mut repos: BTreeSet<String> = heads.keys().cloned().collect();
    let mut pulls_in: BTreeMap<String, Vec<TrackedPr>> = BTreeMap::new();
    for row in pulls {
        repos.insert(row.pr.repo.clone());
        pulls_in.entry(row.pr.repo.clone()).or_default().push(row);
    }
    let mut issues_in: BTreeMap<String, Vec<TrackedIssue>> = BTreeMap::new();
    for row in issues {
        repos.insert(row.issue.repo.clone());
        issues_in
            .entry(row.issue.repo.clone())
            .or_default()
            .push(row);
    }
    (repos, pulls_in, issues_in)
}

fn group_by_number(items: &[GitHubItem]) -> BTreeMap<i64, Vec<GitHubItem>> {
    let mut grouped: BTreeMap<i64, Vec<GitHubItem>> = BTreeMap::new();
    for item in items {
        grouped.entry(item.number).or_default().push(item.clone());
    }
    grouped
}

fn merge_pass(dst: &mut GitHubPass, mut src: GitHubPass) {
    dst.room_prs.append(&mut src.room_prs);
    dst.prs.append(&mut src.prs);
    dst.issues.append(&mut src.issues);
    dst.heads.append(&mut src.heads);
    dst.main_cis.append(&mut src.main_cis);
    dst.feeds.append(&mut src.feeds);
    dst.items.append(&mut src.items);
}

fn is_pass_empty(pass: &GitHubPass) -> bool {
    pass.room_prs.is_empty()
        && pass.prs.is_empty()
        && pass.issues.is_empty()
        && pass.heads.is_empty()
        && pass.main_cis.is_empty()
        && pass.feeds.is_empty()
        && pass.items.is_empty()
}
