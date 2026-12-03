use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer};

use crate::time::{GHOST_SUITE_AGE_MS, parse_rfc3339_ms};
use crate::types::{Observed, PrCI, PrMerge, PrReview, PrState, Review};

pub const GHOST_LOGIN: &str = "ghost";
pub const AGENT_MARKER: &str = "🤖";

pub(crate) fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CiRule {
    MainHead,
    PullHead,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlAuthor {
    #[serde(default)]
    pub login: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlPageInfo {
    #[serde(rename = "hasNextPage", default)]
    pub has_next_page: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlPrNumberNode {
    #[serde(default)]
    pub number: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlMatchingPrs {
    #[serde(default)]
    pub nodes: Vec<GqlPrNumberNode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlWorkflowId {
    #[serde(default)]
    pub id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlContextWorkflowRun {
    #[serde(default)]
    pub event: String,
    #[serde(rename = "runNumber", default)]
    pub run_number: i64,
    #[serde(default)]
    pub workflow: GqlWorkflowId,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlContextCheckSuite {
    #[serde(default, deserialize_with = "null_default")]
    pub conclusion: String,
    #[serde(rename = "matchingPullRequests", default)]
    pub matching_pull_requests: GqlMatchingPrs,
    #[serde(rename = "workflowRun", default)]
    pub workflow_run: Option<GqlContextWorkflowRun>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlContextNode {
    #[serde(rename = "__typename", default)]
    pub typename: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default, deserialize_with = "null_default")]
    pub conclusion: String,
    #[serde(rename = "detailsUrl", default, deserialize_with = "null_default")]
    pub details_url: String,
    #[serde(default)]
    pub context: String,
    #[serde(default)]
    pub state: String,
    #[serde(rename = "targetUrl", default, deserialize_with = "null_default")]
    pub target_url: String,
    #[serde(rename = "checkSuite", default, deserialize_with = "null_default")]
    pub check_suite: GqlContextCheckSuite,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlContexts {
    #[serde(rename = "totalCount", default)]
    pub total_count: usize,
    #[serde(rename = "pageInfo", default)]
    pub page_info: GqlPageInfo,
    #[serde(default)]
    pub nodes: Vec<GqlContextNode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlRollup {
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub contexts: GqlContexts,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlAppSlug {
    #[serde(default)]
    pub slug: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlCount {
    #[serde(rename = "totalCount", default)]
    pub total_count: usize,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlWorkflowName {
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlSuiteWorkflowRun {
    #[serde(default)]
    pub event: String,
    #[serde(default)]
    pub workflow: GqlWorkflowName,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlSuiteNode {
    #[serde(default)]
    pub status: String,
    #[serde(default, deserialize_with = "null_default")]
    pub conclusion: String,
    #[serde(default, deserialize_with = "null_default")]
    pub app: GqlAppSlug,
    #[serde(rename = "createdAt", default)]
    pub created_at: String,
    #[serde(rename = "checkRuns", default)]
    pub check_runs: GqlCount,
    #[serde(rename = "workflowRun", default)]
    pub workflow_run: Option<GqlSuiteWorkflowRun>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlSuites {
    #[serde(rename = "totalCount", default)]
    pub total_count: usize,
    #[serde(rename = "pageInfo", default)]
    pub page_info: GqlPageInfo,
    #[serde(default)]
    pub nodes: Vec<GqlSuiteNode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlHeadRepo {
    #[serde(rename = "nameWithOwner", default)]
    pub name_with_owner: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlOpinionatedReview {
    #[serde(default)]
    pub author: Option<GqlAuthor>,
    #[serde(default)]
    pub state: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlOpinionatedReviews {
    #[serde(default)]
    pub nodes: Vec<GqlOpinionatedReview>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlCommitInner {
    #[serde(default)]
    pub oid: String,
    #[serde(rename = "checkSuites", default)]
    pub check_suites: GqlSuites,
    #[serde(rename = "statusCheckRollup", default)]
    pub status_check_rollup: Option<GqlRollup>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlCommitNode {
    #[serde(default)]
    pub commit: GqlCommitInner,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlCommits {
    #[serde(default)]
    pub nodes: Vec<GqlCommitNode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlReviewNode {
    #[serde(rename = "fullDatabaseId", default, deserialize_with = "null_default")]
    pub id: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub author: Option<GqlAuthor>,
    #[serde(rename = "submittedAt", default)]
    pub submitted_at: Option<String>,
    #[serde(rename = "lastEditedAt", default)]
    pub last_edited_at: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlReviews {
    #[serde(default)]
    pub nodes: Vec<GqlReviewNode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlCommentNode {
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub author: Option<GqlAuthor>,
    #[serde(rename = "createdAt", default)]
    pub created_at: String,
    #[serde(rename = "lastEditedAt", default)]
    pub last_edited_at: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlComments {
    #[serde(default)]
    pub nodes: Vec<GqlCommentNode>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GqlPull {
    #[serde(default)]
    pub number: i64,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub merged: bool,
    #[serde(rename = "headRefOid", default)]
    pub head_ref_oid: String,
    #[serde(rename = "headRefName", default)]
    pub head_ref_name: String,
    #[serde(rename = "headRepository", default)]
    pub head_repository: Option<GqlHeadRepo>,
    #[serde(default)]
    pub mergeable: String,
    #[serde(rename = "mergeStateStatus", default)]
    pub merge_state_status: String,
    #[serde(rename = "reviewDecision", default)]
    pub review_decision: Option<String>,
    #[serde(rename = "latestOpinionatedReviews", default)]
    pub latest_opinionated_reviews: GqlOpinionatedReviews,
    #[serde(default)]
    pub commits: GqlCommits,
    #[serde(default)]
    pub reviews: GqlReviews,
    #[serde(default)]
    pub comments: GqlComments,
}

pub fn login(author: Option<&GqlAuthor>) -> &str {
    match author {
        Some(a) => a.login.as_str(),
        None => GHOST_LOGIN,
    }
}

pub fn agent_wrote(body: &str) -> bool {
    body.trim_start_matches(['>', ' ', '\t', '\r', '\n'])
        .starts_with(AGENT_MARKER)
}

pub fn dispatched(event: &str) -> bool {
    event == "workflow_dispatch" || event == "repository_dispatch"
}

pub fn verdict_line(body: &str) -> Option<(PrReview, &str)> {
    let (_, after_first) = body.split_once('\n')?;
    let second_line = after_first.split('\n').next().unwrap_or(after_first);
    let trimmed = second_line.trim_end_matches([' ', '\t']);
    let inner = trimmed.strip_prefix("**Verdict: ")?.strip_suffix("**")?;
    let (review, sha) = if let Some(sha) = inner.strip_prefix("Approved at ") {
        (PrReview::Approved, sha)
    } else {
        let sha = inner.strip_prefix("Changes requested at ")?;
        (PrReview::ChangesRequested, sha)
    };
    if !(12..=40).contains(&sha.len()) {
        return None;
    }
    if !sha
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    Some((review, sha))
}

pub fn summarize_ci(
    rollup: Option<&GqlRollup>,
    suites: &GqlSuites,
    rule: CiRule,
    pr: i64,
    now_ms: i64,
) -> (PrCI, Vec<String>) {
    let mut pending = suites.page_info.has_next_page || suites.total_count > suites.nodes.len();
    let mut failed_suites = Vec::new();
    for suite in &suites.nodes {
        if suite.status != "COMPLETED" {
            if !is_ghost_suite(suite, now_ms) {
                pending = true;
            }
            continue;
        }
        if matches!(
            suite.conclusion.as_str(),
            "FAILURE" | "STARTUP_FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED"
        ) {
            let name = suite
                .workflow_run
                .as_ref()
                .map_or(suite.app.slug.as_str(), |r| r.workflow.name.as_str());
            failed_suites.push(format!("{name} (workflow run failed)"));
        }
    }
    let (ci, failed) = summarize_contexts(rollup, rule, pr);
    if (ci != PrCI::Failure || failed.is_empty()) && !failed_suites.is_empty() {
        return (PrCI::Failure, failed_suites);
    }
    if pending && (ci != PrCI::Failure || failed.is_empty()) {
        return (PrCI::Pending, Vec::new());
    }
    (ci, failed)
}

fn is_ghost_suite(suite: &GqlSuiteNode, now_ms: i64) -> bool {
    if suite.status != "QUEUED"
        || suite.workflow_run.is_some()
        || suite.app.slug == "github-actions"
        || suite.check_runs.total_count != 0
    {
        return false;
    }
    let Some(created_ms) = parse_rfc3339_ms(&suite.created_at) else {
        return false;
    };
    now_ms - created_ms > GHOST_SUITE_AGE_MS
}

pub fn summarize_contexts(
    rollup: Option<&GqlRollup>,
    rule: CiRule,
    pr: i64,
) -> (PrCI, Vec<String>) {
    let mut pending = rollup.is_some_and(|r| {
        r.contexts.page_info.has_next_page || r.contexts.total_count > r.contexts.nodes.len()
    });
    if pending && rollup.is_some_and(|r| r.contexts.nodes.is_empty()) {
        return (PrCI::Pending, Vec::new());
    }
    let Some(rollup) = rollup else {
        return (PrCI::None, Vec::new());
    };
    if rollup.state == "SUCCESS" && rollup.contexts.nodes.is_empty() {
        return (PrCI::None, Vec::new());
    }
    if !rollup.contexts.nodes.is_empty() {
        return evaluate_context_nodes(&rollup.contexts.nodes, pr, &mut pending);
    }
    if pending || rule == CiRule::MainHead {
        return (PrCI::Pending, Vec::new());
    }
    let ci = match rollup.state.as_str() {
        "FAILURE" | "ERROR" => PrCI::Failure,
        _ => PrCI::Pending,
    };
    (ci, Vec::new())
}

fn evaluate_context_nodes(
    nodes: &[GqlContextNode],
    pr: i64,
    pending: &mut bool,
) -> (PrCI, Vec<String>) {
    let (keys, finished) = collect_finished_jobs(nodes, pr);
    let mut ci = PrCI::Success;
    let mut failed = Vec::new();
    let mut cancelled = Vec::new();
    let mut ran = false;
    for (idx, check) in nodes.iter().enumerate() {
        if is_replaced_cancellation(check, keys[idx].as_ref(), &finished) {
            continue;
        }
        if check.conclusion != "SKIPPED" {
            ran = true;
        }
        classify_context(check, &mut ci, pending, &mut failed, &mut cancelled);
    }
    if ci != PrCI::Failure && *pending {
        return (PrCI::Pending, Vec::new());
    }
    if ci != PrCI::Failure && !cancelled.is_empty() {
        ci = PrCI::Cancelled;
        failed = cancelled;
    }
    if !ran {
        return (PrCI::None, Vec::new());
    }
    (ci, failed)
}

type JobKey = (String, String);

fn collect_finished_jobs(
    nodes: &[GqlContextNode],
    pr: i64,
) -> (Vec<Option<JobKey>>, BTreeMap<JobKey, i64>) {
    let mut keys = vec![None; nodes.len()];
    let mut finished: BTreeMap<JobKey, i64> = BTreeMap::new();
    if pr == 0 {
        return (keys, finished);
    }
    for (idx, check) in nodes.iter().enumerate() {
        let suite = &check.check_suite;
        let Some(run) = suite.workflow_run.as_ref() else {
            continue;
        };
        if run.event != "pull_request"
            || run.workflow.id.is_empty()
            || suite.matching_pull_requests.nodes.len() != 1
            || suite.matching_pull_requests.nodes[0].number != pr
        {
            continue;
        }
        let key = (run.workflow.id.clone(), check.name.clone());
        keys[idx] = Some(key.clone());
        if check.status == "COMPLETED"
            && check.conclusion != "CANCELLED"
            && suite.conclusion != "CANCELLED"
        {
            let entry = finished.entry(key).or_insert(0);
            *entry = (*entry).max(run.run_number);
        }
    }
    (keys, finished)
}

fn is_replaced_cancellation(
    check: &GqlContextNode,
    key: Option<&JobKey>,
    finished: &BTreeMap<JobKey, i64>,
) -> bool {
    if check.conclusion != "CANCELLED" {
        return false;
    }
    let (Some(key), Some(run)) = (key, check.check_suite.workflow_run.as_ref()) else {
        return false;
    };
    finished.get(key).is_some_and(|max_run| *max_run > run.run_number)
}

fn classify_context(
    check: &GqlContextNode,
    ci: &mut PrCI,
    pending: &mut bool,
    failed: &mut Vec<String>,
    cancelled: &mut Vec<String>,
) {
    let is_status = check.typename == "StatusContext";
    let name = if is_status {
        check.context.as_str()
    } else {
        check.name.as_str()
    };
    let is_pending = (is_status && matches!(check.state.as_str(), "PENDING" | "EXPECTED"))
        || (!is_status && check.status != "COMPLETED");
    let is_ok = (is_status && check.state == "SUCCESS")
        || matches!(check.conclusion.as_str(), "SUCCESS" | "SKIPPED" | "NEUTRAL");
    if is_pending {
        *pending = true;
    } else if is_ok {
    } else if check.conclusion == "CANCELLED" {
        if !cancelled.iter().any(|existing| existing == name) {
            cancelled.push(name.to_string());
        }
    } else {
        *ci = PrCI::Failure;
        failed.push(name.to_string());
    }
}

impl GqlPull {
    pub fn observed(&self, viewer: &str, now_ms: i64) -> Observed {
        let state = if self.merged {
            PrState::Merged
        } else if self.state == "CLOSED" {
            PrState::Closed
        } else {
            PrState::Open
        };
        let head_repo = self
            .head_repository
            .as_ref()
            .map_or_else(String::new, |r| r.name_with_owner.clone());
        let merge = parse_merge(&self.mergeable, &self.merge_state_status);
        let mut review = parse_review(self);
        let mut own_review = is_own_opinionated_review(self, review, viewer);
        if let Some(verdict) = latest_verdict(self, viewer)
            && review != PrReview::ChangesRequested
        {
            review = verdict;
            own_review = true;
        }
        let (ci, failed_checks) = observe_commit_ci(self, now_ms);
        Observed {
            own_review,
            number: self.number,
            state,
            head: self.head_ref_oid.clone(),
            head_repo,
            head_branch: self.head_ref_name.clone(),
            review,
            ci,
            merge,
            failed_checks,
            reviews: collect_reviews(&self.reviews.nodes),
        }
    }
}

fn parse_merge(mergeable: &str, merge_state: &str) -> PrMerge {
    if mergeable == "CONFLICTING" || merge_state == "DIRTY" {
        return PrMerge::Conflict;
    }
    if mergeable != "MERGEABLE" {
        return PrMerge::Unknown;
    }
    match merge_state {
        "BLOCKED" => PrMerge::Blocked,
        "BEHIND" => PrMerge::Behind,
        "DRAFT" => PrMerge::Draft,
        "UNSTABLE" => PrMerge::Unstable,
        "CLEAN" | "HAS_HOOKS" | "" => PrMerge::Clean,
        _ => PrMerge::Unknown,
    }
}

fn parse_review(pull: &GqlPull) -> PrReview {
    match pull.review_decision.as_deref() {
        Some("APPROVED") => PrReview::Approved,
        Some("CHANGES_REQUESTED") => PrReview::ChangesRequested,
        Some("REVIEW_REQUIRED") => PrReview::ReviewRequired,
        _ => {
            let mut out = PrReview::None;
            for review in &pull.latest_opinionated_reviews.nodes {
                if review.state == "CHANGES_REQUESTED" {
                    return PrReview::ChangesRequested;
                }
                if review.state == "APPROVED" {
                    out = PrReview::Approved;
                }
            }
            out
        }
    }
}

fn is_own_opinionated_review(pull: &GqlPull, review: PrReview, viewer: &str) -> bool {
    let mut matching = false;
    let mut outside = false;
    for node in &pull.latest_opinionated_reviews.nodes {
        let hit = (review == PrReview::Approved && node.state == "APPROVED")
            || (review == PrReview::ChangesRequested && node.state == "CHANGES_REQUESTED");
        if hit {
            matching = true;
            if login(node.author.as_ref()) != viewer {
                outside = true;
            }
        }
    }
    matching && !outside
}

fn latest_verdict(pull: &GqlPull, viewer: &str) -> Option<PrReview> {
    if viewer.is_empty() {
        return None;
    }
    let mut statements: Vec<(&str, &str, i64)> = Vec::new();
    for comment in &pull.comments.nodes {
        let ts = comment
            .last_edited_at
            .as_deref()
            .unwrap_or(comment.created_at.as_str());
        let at_ms = parse_rfc3339_ms(ts).unwrap_or(0);
        statements.push((comment.body.as_str(), login(comment.author.as_ref()), at_ms));
    }
    for review in &pull.reviews.nodes {
        let Some(submitted) = review.submitted_at.as_deref() else {
            continue;
        };
        let ts = review.last_edited_at.as_deref().unwrap_or(submitted);
        let at_ms = parse_rfc3339_ms(ts).unwrap_or(0);
        statements.push((review.body.as_str(), login(review.author.as_ref()), at_ms));
    }
    statements.sort_by_key(|item| item.2);
    let mut verdict = None;
    for (body, author, _) in statements {
        if author == viewer
            && agent_wrote(body)
            && let Some((kind, sha)) = verdict_line(body)
            && pull.head_ref_oid.starts_with(sha)
        {
            verdict = Some(kind);
        }
    }
    verdict
}

fn observe_commit_ci(pull: &GqlPull, now_ms: i64) -> (PrCI, Vec<String>) {
    let Some(first) = pull.commits.nodes.first() else {
        return (PrCI::None, Vec::new());
    };
    if first.commit.oid != pull.head_ref_oid {
        return (PrCI::Pending, Vec::new());
    }
    summarize_ci(
        first.commit.status_check_rollup.as_ref(),
        &first.commit.check_suites,
        CiRule::PullHead,
        pull.number,
        now_ms,
    )
}

fn collect_reviews(nodes: &[GqlReviewNode]) -> Vec<Review> {
    let mut out = Vec::new();
    for review in nodes {
        if review.state == "PENDING" {
            continue;
        }
        let id = review.id.parse::<i64>().unwrap_or(0);
        out.push(Review {
            id,
            author: login(review.author.as_ref()).to_string(),
            body: review.body.clone(),
            url: review.url.clone(),
        });
    }
    out
}
