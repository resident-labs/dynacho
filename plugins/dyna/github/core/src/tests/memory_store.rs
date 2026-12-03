use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::client::BoxFuture;
use crate::error::GitHubError;
use crate::poller::{PollStore, RepoFeedsMap};
use crate::types::{
    CiFinished, GitHubFeed, GitHubPass, HEADS_KEPT, ListedHead, PrCI, PrChange, PrChangeKind,
    PrChanged, RepoState, RoomPrWatch, TrackedIssue, TrackedPr,
};

#[derive(Default)]
struct StoreState {
    next_reg: u64,
    repos: BTreeMap<String, RepoState>,
    room_watches: BTreeMap<String, Vec<RoomPrWatch>>,
    tracked_prs: BTreeMap<(String, i64), TrackedPr>,
    tracked_issues: BTreeMap<(String, i64), TrackedIssue>,
    feeds: BTreeMap<String, BTreeMap<String, GitHubFeed>>,
    poll_status: BTreeMap<String, String>,
    pr_changed_events: Vec<PrChanged>,
    ci_finished_events: Vec<CiFinished>,
    tracked_wakes: Vec<PrChanged>,
    deliveries: usize,
}

#[derive(Clone, Default)]
pub struct MemoryPollStore {
    state: Arc<Mutex<StoreState>>,
}

impl MemoryPollStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_room_repo(&self, room: &str, repo: &str, pr_events: bool) {
        let mut s = self.state.lock().unwrap();
        s.next_reg += 1;
        let reg = format!("reg_{}", s.next_reg);
        s.repos.insert(
            repo.to_string(),
            RepoState {
                registration: reg,
                head: String::new(),
                unsettled: Vec::new(),
            },
        );
        s.poll_status.remove(repo);
        s.feeds.remove(repo);
        if pr_events {
            s.room_watches
                .entry(repo.to_string())
                .or_default()
                .push(RoomPrWatch {
                    room: room.to_string(),
                    repo: repo.to_string(),
                    census_at: 0,
                    rows: BTreeMap::new(),
                });
        }
    }

    pub fn remove_room_repo(&self, room: &str, repo: &str) {
        let mut s = self.state.lock().unwrap();
        s.repos.remove(repo);
        s.feeds.remove(repo);
        s.poll_status.remove(repo);
        if let Some(watches) = s.room_watches.get_mut(repo) {
            watches.retain(|w| w.room != room);
            if watches.is_empty() {
                s.room_watches.remove(repo);
            }
        }
    }

    pub fn track_pr(&self, row: TrackedPr) {
        let mut s = self.state.lock().unwrap();
        s.tracked_prs
            .insert((row.pr.repo.clone(), row.pr.number), row);
    }

    pub fn get_pr(&self, repo: &str, number: i64) -> Option<TrackedPr> {
        self.state
            .lock()
            .unwrap()
            .tracked_prs
            .get(&(repo.to_string(), number))
            .cloned()
    }

    pub fn pr_poll_status(&self, repo: &str) -> String {
        self.state
            .lock()
            .unwrap()
            .poll_status
            .get(repo)
            .cloned()
            .unwrap_or_default()
    }

    pub fn pr_changed_events(&self) -> Vec<PrChanged> {
        self.state.lock().unwrap().pr_changed_events.clone()
    }

    pub fn ci_finished_events(&self) -> Vec<CiFinished> {
        self.state.lock().unwrap().ci_finished_events.clone()
    }

    pub fn tracked_wakes(&self) -> Vec<PrChanged> {
        self.state.lock().unwrap().tracked_wakes.clone()
    }

    pub fn deliveries(&self) -> usize {
        self.state.lock().unwrap().deliveries
    }

    pub fn feeds_for(&self, repo: &str) -> BTreeMap<String, GitHubFeed> {
        self.state
            .lock()
            .unwrap()
            .feeds
            .get(repo)
            .cloned()
            .unwrap_or_default()
    }

    pub fn watches_for(&self, repo: &str) -> Vec<RoomPrWatch> {
        self.state
            .lock()
            .unwrap()
            .room_watches
            .get(repo)
            .cloned()
            .unwrap_or_default()
    }

    pub fn head_for(&self, repo: &str) -> RepoState {
        self.state
            .lock()
            .unwrap()
            .repos
            .get(repo)
            .cloned()
            .unwrap_or_default()
    }
}

impl PollStore for MemoryPollStore {
    fn tracked_prs<'a>(&'a self) -> BoxFuture<'a, Result<Vec<TrackedPr>, GitHubError>> {
        let out = self
            .state
            .lock()
            .unwrap()
            .tracked_prs
            .values()
            .cloned()
            .collect();
        Box::pin(async move { Ok(out) })
    }

    fn tracked_issues<'a>(&'a self) -> BoxFuture<'a, Result<Vec<TrackedIssue>, GitHubError>> {
        let out = self
            .state
            .lock()
            .unwrap()
            .tracked_issues
            .values()
            .cloned()
            .collect();
        Box::pin(async move { Ok(out) })
    }

    fn repo_heads<'a>(
        &'a self,
        _now_ms: i64,
    ) -> BoxFuture<'a, Result<BTreeMap<String, RepoState>, GitHubError>> {
        let out = self.state.lock().unwrap().repos.clone();
        Box::pin(async move { Ok(out) })
    }

    fn github_feeds<'a>(&'a self) -> BoxFuture<'a, Result<RepoFeedsMap, GitHubError>> {
        let out = self.state.lock().unwrap().feeds.clone();
        Box::pin(async move { Ok(out) })
    }

    fn room_pr_watches<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Vec<RoomPrWatch>, GitHubError>> {
        let out = self
            .state
            .lock()
            .unwrap()
            .room_watches
            .get(repo)
            .cloned()
            .unwrap_or_default();
        Box::pin(async move { Ok(out) })
    }

    fn set_pr_poll_status(&self, repo: &str, registration: &str, status: &str) -> bool {
        let mut s = self.state.lock().unwrap();
        let current = s
            .repos
            .get(repo)
            .map_or("", |r| r.registration.as_str());
        if !registration.is_empty() && current != registration {
            return false;
        }
        let prev = s.poll_status.get(repo).cloned().unwrap_or_default();
        if status.is_empty() {
            s.poll_status.remove(repo);
        } else {
            s.poll_status.insert(repo.to_string(), status.to_string());
        }
        prev != status
    }

    fn apply_pr_poll<'a>(
        &'a self,
        pass: GitHubPass,
        now_ms: i64,
    ) -> BoxFuture<'a, Result<(), GitHubError>> {
        let mut s = self.state.lock().unwrap();
        apply_pass_locked(&mut s, pass, now_ms);
        Box::pin(async { Ok(()) })
    }
}

fn reg_valid(s: &StoreState, pass: &GitHubPass, repo: &str) -> bool {
    let Some(expected) = pass.registrations.get(repo) else {
        return true;
    };
    if expected.is_empty() {
        return true;
    }
    s.repos
        .get(repo)
        .is_some_and(|r| r.registration == *expected)
}

fn apply_pass_locked(s: &mut StoreState, pass: GitHubPass, now_ms: i64) {
    for feed in &pass.feeds {
        if !reg_valid(s, &pass, &feed.repo) {
            continue;
        }
        s.feeds
            .entry(feed.repo.clone())
            .or_default()
            .insert(feed.feed.clone(), feed.clone());
    }
    for head in &pass.heads {
        if !reg_valid(s, &pass, &head.repo) {
            continue;
        }
        if let Some(repo_state) = s.repos.get_mut(&head.repo) {
            let had_head = !repo_state.head.is_empty();
            repo_state.head = head.head.clone();
            if had_head {
                repo_state.unsettled.push(ListedHead {
                    sha: head.head.clone(),
                    seen_at_ms: now_ms,
                });
                if repo_state.unsettled.len() > HEADS_KEPT {
                    let drop_count = repo_state.unsettled.len() - HEADS_KEPT;
                    repo_state.unsettled.drain(0..drop_count);
                }
            }
        }
    }
    for main_ci in &pass.main_cis {
        if let Some(repo_state) = s.repos.get_mut(&main_ci.repo) {
            repo_state.unsettled.retain(|h| h.sha != main_ci.head);
        }
    }
    apply_tracked_updates(s, &pass);
    apply_room_pr_passes(s, &pass, now_ms);
}

fn apply_tracked_updates(s: &mut StoreState, pass: &GitHubPass) {
    let mut wake_changes = Vec::new();
    for update in &pass.prs {
        let key = (update.pr.repo.clone(), update.pr.number);
        let session_id = if let Some(row) = s.tracked_prs.get_mut(&key) {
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
            Some(row.session_id.clone())
        } else {
            None
        };
        if let (Some(session_id), Some(change)) = (session_id, &update.change) {
            record_ci_finished(s, change, &session_id);
            if !change.kinds.is_empty() {
                wake_changes.push(change.clone());
            }
        }
    }
    if !wake_changes.is_empty() {
        s.deliveries += 1;
        s.tracked_wakes.push(PrChanged {
            changes: wake_changes,
            issues: Vec::new(),
        });
    }
}

fn apply_room_pr_passes(s: &mut StoreState, pass: &GitHubPass, now_ms: i64) {
    for room_pass in &pass.room_prs {
        if !reg_valid(s, pass, &room_pass.repo) {
            continue;
        }
        if let Some(watches) = s.room_watches.get_mut(&room_pass.repo) {
            for watch in watches {
                if watch.room != room_pass.room {
                    continue;
                }
                if room_pass.census_complete && watch.census_at == 0 {
                    watch.census_at = now_ms;
                }
                for row in &room_pass.rows {
                    watch.rows.insert(row.pr.number, row.clone());
                }
            }
        }
        let mut emitted = Vec::new();
        for change in &room_pass.changes {
            record_ci_finished(s, change, "");
            if !change.kinds.is_empty() {
                emitted.push(change.clone());
            }
        }
        if !emitted.is_empty() {
            s.pr_changed_events.push(PrChanged {
                changes: emitted,
                issues: Vec::new(),
            });
        }
    }
}

fn record_ci_finished(s: &mut StoreState, change: &PrChange, session: &str) {
    let result = if change.kinds.contains(&PrChangeKind::CiPassed) {
        Some(PrCI::Success)
    } else if change.kinds.contains(&PrChangeKind::CiFailed) {
        Some(PrCI::Failure)
    } else if change.kinds.contains(&PrChangeKind::CiCancelled) {
        Some(PrCI::Cancelled)
    } else {
        None
    };
    if let Some(result) = result {
        s.ci_finished_events.push(CiFinished {
            repo: change.pr.repo.clone(),
            number: change.pr.number,
            head: change.pr.head.clone(),
            url: change.pr.url.clone(),
            result,
            session: session.to_string(),
        });
    }
}
