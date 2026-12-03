use crate::ci::agent_wrote;
use crate::excerpt::shorten;
use crate::time::{CI_GRACE_MS, OWN_WAKE_GAP_MS};
use crate::types::{
    FeedItem, GitHubAction, GitHubItem, GitHubKind, IssueChange, IssueState, IssueUpdate,
    ItemMeta, Observed, PrCI, PrChange, PrChangeKind, PrComment, PrMerge, PrPush, PrReview,
    PrState, PrSummary, PrUpdate, TrackedIssue, TrackedPr,
};

pub const MAX_CHECKS: usize = 5;
pub const MAX_COMMENTS: usize = 5;

#[derive(Debug, Clone, Copy)]
pub struct CompareContext<'a> {
    pub viewer: &'a str,
    pub now_ms: i64,
}

#[derive(Debug, Clone, Default)]
pub struct Reading {
    pub comments: Vec<GitHubItem>,
    pub actions: Vec<GitHubItem>,
    pub held: Vec<GitHubItem>,
    pub own_news: bool,
}

pub fn within_gap(at_ms: i64, now_ms: i64) -> bool {
    now_ms < at_ms.saturating_add(OWN_WAKE_GAP_MS)
}

pub fn needs_read(row: &TrackedPr, now_ms: i64) -> bool {
    let waiting_for_checks =
        row.pr.ci == PrCI::None && now_ms < row.meta.head_at.saturating_add(CI_GRACE_MS);
    row.pr.ci == PrCI::Unread
        || row.pr.ci == PrCI::Pending
        || waiting_for_checks
        || row.meta.recheck
}

pub fn reopens(items: &[GitHubItem]) -> bool {
    items
        .iter()
        .any(|item| item.action == GitHubAction::Reopened)
}

pub fn sift(items: &[GitHubItem], now_ms: i64, open: bool, own_wake_at: i64) -> Reading {
    let mut reading = Reading::default();
    let waiting = open && within_gap(own_wake_at, now_ms);
    for item in items {
        match item.action {
            GitHubAction::Opened | GitHubAction::ForcePushed | GitHubAction::Mentioned => {}
            GitHubAction::Commented | GitHubAction::ReviewCommented | GitHubAction::Reviewed => {
                let own = !item.outside;
                if item.text.is_empty() || (own && agent_wrote(&item.text)) {
                    continue;
                }
                if item.action == GitHubAction::Commented && item.actor.ends_with("[bot]") {
                    continue;
                }
                if own && waiting {
                    reading.held.push(item.clone());
                } else {
                    reading.comments.push(item.clone());
                    reading.own_news = reading.own_news || own;
                }
            }
            _ => reading.actions.push(item.clone()),
        }
    }
    reading
}

impl Reading {
    pub fn limit(&mut self, news: bool, open: bool, woke_at: i64, now_ms: i64) -> i64 {
        if self.actions.is_empty() || news {
            return woke_at;
        }
        if open && within_gap(woke_at, now_ms) {
            self.held.append(&mut self.actions);
            return woke_at;
        }
        now_ms
    }

    pub fn shown(&self) -> (Vec<PrComment>, usize) {
        let count = self.comments.len().min(MAX_COMMENTS);
        let out = self.comments[..count]
            .iter()
            .map(|item| PrComment {
                author: item.actor.clone(),
                body: item.text.clone(),
                url: item.url.clone(),
                outside: item.outside,
            })
            .collect();
        (out, self.comments.len().saturating_sub(MAX_COMMENTS))
    }

    pub fn kinds(&self, mut read: Vec<PrChangeKind>) -> Vec<PrChangeKind> {
        if !self.comments.is_empty() {
            read.push(PrChangeKind::Comment);
        }
        let has_extra_action = self.actions.iter().any(|item| {
            item.action
                .to_change_kind()
                .is_none_or(|kind| !read.contains(&kind))
        });
        if has_extra_action {
            read.push(PrChangeKind::Metadata);
        }
        read
    }
}

fn refresh(meta: &mut ItemMeta, listed: &FeedItem, repo: &str) -> Vec<GitHubItem> {
    let mut edits = Vec::new();
    if !meta.body.is_empty() && meta.body != listed.meta.body {
        let mut edit = GitHubItem::new(GitHubAction::Edited);
        edit.repo = repo.to_string();
        edit.number = listed.number;
        edit.kind = listed.kind;
        edit.author = listed.author.clone();
        edit.url = listed.url.clone();
        edits.push(edit);
    }
    meta.labels = listed.meta.labels.clone();
    meta.assignees = listed.meta.assignees.clone();
    meta.milestone = listed.meta.milestone.clone();
    meta.body = listed.meta.body.clone();
    edits
}

fn note_writer(meta: &mut ItemMeta, items: &[GitHubItem]) {
    for item in items {
        if matches!(
            item.action,
            GitHubAction::Renamed | GitHubAction::Labeled | GitHubAction::Milestoned
        ) && item.outside
        {
            meta.edited_by = item.actor.clone();
        }
    }
}

struct SettleParams {
    kinds: usize,
    open: bool,
    own_wake_at: i64,
    now_ms: i64,
}

fn settle(
    items: &[GitHubItem],
    meta: &mut ItemMeta,
    woke_at: &mut i64,
    params: SettleParams,
) -> (Reading, bool) {
    let mut combined = meta.waiting.clone();
    combined.extend_from_slice(items);
    let mut found = sift(&combined, params.now_ms, params.open, params.own_wake_at);
    *woke_at = found.limit(
        params.kinds + found.comments.len() > 0,
        params.open,
        *woke_at,
        params.now_ms,
    );
    meta.waiting = std::mem::take(&mut found.held);
    let tell = !found.comments.is_empty() || !found.actions.is_empty();
    (found, tell)
}

pub fn compare_pr(
    row: &TrackedPr,
    items: &[GitHubItem],
    listed: Option<&FeedItem>,
    seen: Option<&Observed>,
    ctx: CompareContext<'_>,
) -> (PrUpdate, bool) {
    let mut next = row.pr.clone();
    let mut meta = row.meta.clone();
    let mut update = PrUpdate {
        was: row.pr.state,
        head_repo: row.head_repo.clone(),
        head_branch: row.head_branch.clone(),
        ci_told: row.ci_told.clone(),
        seen_reviews: row.seen_reviews,
        own_wake_at: row.own_wake_at,
        meta_wake_at: row.meta_wake_at,
        ..PrUpdate::default()
    };
    let mut items_vec = items.to_vec();
    apply_pr_listed(row, listed, &mut next, &mut meta, &mut items_vec);
    let mut kinds = draft_change_kinds(row.pr.draft, next.draft);
    if let Some(seen) = seen {
        apply_pr_observed(row, seen, ctx, &mut PrObservedTarget {
            next: &mut next,
            meta: &mut meta,
            update: &mut update,
            items: &mut items_vec,
        });
    }
    apply_pr_state_events(&items_vec, seen, &mut next);
    let failed = collect_pr_kinds(row, &next, seen, &mut update, &mut kinds);
    note_writer(&mut meta, &items_vec);
    update.pr = next;
    update.meta = meta;
    if row.baseline {
        update.meta.waiting.clear();
        return (update, true);
    }
    finalize_pr_update(row, &items_vec, seen, ctx, PrFinalize {
        update,
        kinds,
        failed,
    })
}

fn apply_pr_listed(
    row: &TrackedPr,
    listed: Option<&FeedItem>,
    next: &mut PrSummary,
    meta: &mut ItemMeta,
    items: &mut Vec<GitHubItem>,
) {
    if let Some(listed) = listed {
        next.url = listed.url.clone();
        next.title = listed.title.clone();
        next.author = listed.author.clone();
        next.draft = listed.draft;
        items.extend(refresh(meta, listed, &row.pr.repo));
    } else {
        for item in items.iter() {
            match item.action {
                GitHubAction::ConvertedToDraft => next.draft = true,
                GitHubAction::ReadyForReview => next.draft = false,
                _ => {}
            }
        }
    }
}

fn draft_change_kinds(was_draft: bool, is_draft: bool) -> Vec<PrChangeKind> {
    if is_draft == was_draft {
        return Vec::new();
    }
    if is_draft {
        vec![PrChangeKind::Draft]
    } else {
        vec![PrChangeKind::Ready]
    }
}

struct PrObservedTarget<'a> {
    next: &'a mut PrSummary,
    meta: &'a mut ItemMeta,
    update: &'a mut PrUpdate,
    items: &'a mut Vec<GitHubItem>,
}

fn apply_pr_observed(
    row: &TrackedPr,
    seen: &Observed,
    ctx: CompareContext<'_>,
    target: &mut PrObservedTarget<'_>,
) {
    target.next.state = seen.state;
    target.next.head = seen.head.clone();
    target.next.review = seen.review;
    target.next.ci = seen.ci;
    target.next.cancelled_checks.clear();
    if seen.ci == PrCI::Cancelled {
        target.next.cancelled_checks = seen
            .failed_checks
            .iter()
            .take(MAX_CHECKS)
            .cloned()
            .collect();
    }
    target.meta.cancelled_checks = target.next.cancelled_checks.clone();
    target.update.head_repo = seen.head_repo.clone();
    if !seen.head_branch.is_empty() {
        target.update.head_branch = seen.head_branch.clone();
    }
    if seen.merge != PrMerge::Unknown {
        target.next.merge = seen.merge;
    }
    target.meta.recheck = seen.merge == PrMerge::Unknown;
    if seen.head != row.pr.head {
        target.meta.head_at = ctx.now_ms;
    }
    for review in &seen.reviews {
        if review.id > target.update.seen_reviews {
            target.update.seen_reviews = review.id;
            target.items.push(GitHubItem {
                repo: row.pr.repo.clone(),
                number: row.pr.number,
                kind: GitHubKind::Pr,
                action: GitHubAction::Reviewed,
                actor: review.author.clone(),
                author: String::new(),
                url: review.url.clone(),
                detail: String::new(),
                text: shorten(&review.body),
                outside: review.author != ctx.viewer,
            });
        }
    }
}

fn apply_pr_state_events(items: &[GitHubItem], seen: Option<&Observed>, next: &mut PrSummary) {
    for item in items {
        match item.action {
            GitHubAction::Merged => next.state = PrState::Merged,
            GitHubAction::Closed => next.state = PrState::Closed,
            GitHubAction::Reopened => next.state = PrState::Open,
            _ => {}
        }
    }
    if seen.is_some_and(|s| s.state == PrState::Merged) {
        next.state = PrState::Merged;
    }
}

fn collect_pr_kinds(
    row: &TrackedPr,
    next: &PrSummary,
    seen: Option<&Observed>,
    update: &mut PrUpdate,
    kinds: &mut Vec<PrChangeKind>,
) -> Vec<String> {
    let mut failed = Vec::new();
    if next.state == PrState::Merged && row.pr.state != PrState::Merged {
        kinds.push(PrChangeKind::Merged);
    } else if next.state == PrState::Closed && row.pr.state != PrState::Closed {
        kinds.push(PrChangeKind::Closed);
    } else if next.state == PrState::Open
        && let Some(seen) = seen
    {
        let told = format!("{}:{}", seen.head, seen.ci.as_str());
        if matches!(seen.ci, PrCI::Success | PrCI::Failure | PrCI::Cancelled)
            && told != row.ci_told
        {
            update.ci_told = told;
            match seen.ci {
                PrCI::Cancelled => kinds.push(PrChangeKind::CiCancelled),
                PrCI::Failure => {
                    kinds.push(PrChangeKind::CiFailed);
                    failed = seen.failed_checks.iter().take(MAX_CHECKS).cloned().collect();
                }
                _ => kinds.push(PrChangeKind::CiPassed),
            }
        }
        if seen.review != row.pr.review && seen.review == PrReview::ChangesRequested {
            kinds.push(PrChangeKind::ChangesRequested);
        }
        if seen.review != row.pr.review && seen.review == PrReview::Approved {
            kinds.push(PrChangeKind::Approved);
        }
        if next.merge != row.pr.merge && next.merge == PrMerge::Conflict {
            kinds.push(PrChangeKind::Conflict);
        }
    }
    failed
}

struct PrFinalize {
    update: PrUpdate,
    kinds: Vec<PrChangeKind>,
    failed: Vec<String>,
}

fn finalize_pr_update(
    row: &TrackedPr,
    items: &[GitHubItem],
    seen: Option<&Observed>,
    ctx: CompareContext<'_>,
    mut fin: PrFinalize,
) -> (PrUpdate, bool) {
    let open = fin.update.pr.state == PrState::Open;
    let (found, tell) = settle(
        items,
        &mut fin.update.meta,
        &mut fin.update.meta_wake_at,
        SettleParams {
            kinds: fin.kinds.len(),
            open,
            own_wake_at: row.own_wake_at,
            now_ms: ctx.now_ms,
        },
    );
    let unchanged = fin.update.pr == row.pr
        && fin.update.head_repo == row.head_repo
        && fin.update.ci_told == row.ci_told
        && !tell;
    if unchanged {
        let dirty = fin.update.seen_reviews != row.seen_reviews
            || fin.update.meta != row.meta
            || fin.update.head_branch != row.head_branch;
        return (fin.update, dirty);
    }
    let mut change = PrChange {
        pr: fin.update.pr.clone(),
        kinds: found.kinds(fin.kinds),
        failed_checks: fin.failed,
        outside: fin.update.pr.author != ctx.viewer && fin.update.head_repo != row.pr.repo,
        actions: found.actions.clone(),
        ..PrChange::default()
    };
    if !row.pr.head.is_empty() && fin.update.pr.head != row.pr.head && open {
        change.kinds.push(PrChangeKind::Pushed);
        change.push = Some(PrPush {
            before: row.pr.head.clone(),
            after: fin.update.pr.head.clone(),
        });
    }
    let (comments, more_comments) = found.shown();
    change.comments = comments;
    change.more_comments = more_comments;
    if found.own_news {
        fin.update.own_wake_at = ctx.now_ms;
    }
    change.own_kinds = compute_own_kinds(&change.kinds, seen, &found);
    fin.update.change = Some(change);
    (fin.update, true)
}

fn compute_own_kinds(
    kinds: &[PrChangeKind],
    seen: Option<&Observed>,
    found: &Reading,
) -> Vec<PrChangeKind> {
    let mut own = Vec::new();
    for &kind in kinds {
        let is_own = match kind {
            PrChangeKind::Approved | PrChangeKind::ChangesRequested => {
                seen.is_some_and(|s| s.own_review)
            }
            PrChangeKind::Comment => {
                !found.comments.is_empty() && !found.comments.iter().any(|i| i.outside)
            }
            PrChangeKind::Metadata => {
                !found.actions.is_empty() && !found.actions.iter().any(|i| i.outside)
            }
            _ => false,
        };
        if is_own {
            own.push(kind);
        }
    }
    own
}

pub fn compare_issue(
    row: &TrackedIssue,
    items: &[GitHubItem],
    listed: Option<&FeedItem>,
    state: Option<IssueState>,
    ctx: CompareContext<'_>,
) -> (IssueUpdate, bool) {
    let mut next = row.issue.clone();
    let mut meta = row.meta.clone();
    let mut update = IssueUpdate {
        was: row.issue.state,
        own_wake_at: row.own_wake_at,
        meta_wake_at: row.meta_wake_at,
        ..IssueUpdate::default()
    };
    let mut items_vec = items.to_vec();
    if let Some(listed) = listed {
        next.url = listed.url.clone();
        next.title = listed.title.clone();
        next.author = listed.author.clone();
        items_vec.extend(refresh(&mut meta, listed, &row.issue.repo));
    }
    for item in &items_vec {
        match item.action {
            GitHubAction::Closed => next.state = IssueState::Closed,
            GitHubAction::Reopened => next.state = IssueState::Open,
            _ => {}
        }
    }
    if let Some(state) = state {
        next.state = state;
    }
    next.labels = meta.labels.clone();
    next.assignees = meta.assignees.clone();
    next.milestone = meta.milestone.clone();
    note_writer(&mut meta, &items_vec);
    update.issue = next;
    update.meta = meta;
    if row.baseline {
        update.meta.waiting.clear();
        return (update, true);
    }
    finalize_issue_update(row, &items_vec, ctx, update)
}

fn finalize_issue_update(
    row: &TrackedIssue,
    items: &[GitHubItem],
    ctx: CompareContext<'_>,
    mut update: IssueUpdate,
) -> (IssueUpdate, bool) {
    let mut kinds = Vec::new();
    if update.issue.state == IssueState::Closed && row.issue.state != IssueState::Closed {
        kinds.push(PrChangeKind::Closed);
    }
    let open = update.issue.state == IssueState::Open;
    let (found, tell) = settle(
        items,
        &mut update.meta,
        &mut update.meta_wake_at,
        SettleParams {
            kinds: kinds.len(),
            open,
            own_wake_at: row.own_wake_at,
            now_ms: ctx.now_ms,
        },
    );
    if update.issue == row.issue && !tell {
        let dirty = update.meta != row.meta;
        return (update, dirty);
    }
    let (comments, more_comments) = found.shown();
    let change = IssueChange {
        issue: update.issue.clone(),
        kinds: found.kinds(kinds),
        outside: update.issue.author != ctx.viewer,
        actions: found.actions,
        comments,
        more_comments,
    };
    if found.own_news {
        update.own_wake_at = ctx.now_ms;
    }
    update.change = Some(change);
    (update, true)
}
