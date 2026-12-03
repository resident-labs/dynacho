use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

pub const HEADS_KEPT: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    #[default]
    Open,
    Closed,
    Merged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueState {
    #[default]
    Open,
    Closed,
}

impl IssueState {
    pub fn from_rest(state: &str) -> Option<Self> {
        match state {
            "open" | "OPEN" => Some(Self::Open),
            "closed" | "CLOSED" => Some(Self::Closed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrCI {
    #[default]
    Unread,
    None,
    Pending,
    Success,
    Failure,
    Cancelled,
}

impl PrCI {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unread => "",
            Self::None => "none",
            Self::Pending => "pending",
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Cancelled => "cancelled",
        }
    }
}

impl fmt::Display for PrCI {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrReview {
    #[default]
    None,
    Approved,
    ChangesRequested,
    ReviewRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrMerge {
    #[default]
    Unknown,
    Clean,
    Unstable,
    Draft,
    Conflict,
    Blocked,
    Behind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrChangeKind {
    CiFailed,
    CiCancelled,
    CiPassed,
    ChangesRequested,
    Approved,
    Conflict,
    Merged,
    Closed,
    Comment,
    Metadata,
    Pushed,
    Draft,
    Ready,
    Opened,
}

impl PrChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CiFailed => "ci_failed",
            Self::CiCancelled => "ci_cancelled",
            Self::CiPassed => "ci_passed",
            Self::ChangesRequested => "changes_requested",
            Self::Approved => "approved",
            Self::Conflict => "conflict",
            Self::Merged => "merged",
            Self::Closed => "closed",
            Self::Comment => "comment",
            Self::Metadata => "metadata",
            Self::Pushed => "pushed",
            Self::Draft => "draft",
            Self::Ready => "ready",
            Self::Opened => "opened",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitHubKind {
    #[default]
    Pr,
    Issue,
}

impl fmt::Display for GitHubKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pr => f.write_str("pr"),
            Self::Issue => f.write_str("issue"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitHubAction {
    Opened,
    Closed,
    Reopened,
    Merged,
    Commented,
    ReviewCommented,
    Reviewed,
    Labeled,
    Unlabeled,
    Assigned,
    Unassigned,
    Milestoned,
    Demilestoned,
    Renamed,
    Edited,
    ReviewRequested,
    ReviewRequestRemoved,
    #[serde(rename = "convert_to_draft")]
    ConvertedToDraft,
    ReadyForReview,
    #[serde(rename = "head_ref_force_pushed")]
    ForcePushed,
    Mentioned,
}

impl GitHubAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Opened => "opened",
            Self::Closed => "closed",
            Self::Reopened => "reopened",
            Self::Merged => "merged",
            Self::Commented => "commented",
            Self::ReviewCommented => "review_commented",
            Self::Reviewed => "reviewed",
            Self::Labeled => "labeled",
            Self::Unlabeled => "unlabeled",
            Self::Assigned => "assigned",
            Self::Unassigned => "unassigned",
            Self::Milestoned => "milestoned",
            Self::Demilestoned => "demilestoned",
            Self::Renamed => "renamed",
            Self::Edited => "edited",
            Self::ReviewRequested => "review_requested",
            Self::ReviewRequestRemoved => "review_request_removed",
            Self::ConvertedToDraft => "convert_to_draft",
            Self::ReadyForReview => "ready_for_review",
            Self::ForcePushed => "head_ref_force_pushed",
            Self::Mentioned => "mentioned",
        }
    }

    pub fn from_event_name(name: &str) -> Option<Self> {
        match name {
            "closed" => Some(Self::Closed),
            "reopened" => Some(Self::Reopened),
            "merged" => Some(Self::Merged),
            "labeled" => Some(Self::Labeled),
            "unlabeled" => Some(Self::Unlabeled),
            "assigned" => Some(Self::Assigned),
            "unassigned" => Some(Self::Unassigned),
            "milestoned" => Some(Self::Milestoned),
            "demilestoned" => Some(Self::Demilestoned),
            "renamed" => Some(Self::Renamed),
            "review_requested" => Some(Self::ReviewRequested),
            "review_request_removed" => Some(Self::ReviewRequestRemoved),
            "convert_to_draft" => Some(Self::ConvertedToDraft),
            "ready_for_review" => Some(Self::ReadyForReview),
            "head_ref_force_pushed" => Some(Self::ForcePushed),
            "mentioned" => Some(Self::Mentioned),
            _ => None,
        }
    }

    pub fn to_change_kind(self) -> Option<PrChangeKind> {
        match self {
            Self::Merged => Some(PrChangeKind::Merged),
            Self::Closed => Some(PrChangeKind::Closed),
            Self::Opened => Some(PrChangeKind::Opened),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PrSummary {
    pub repo: String,
    pub number: i64,
    pub url: String,
    pub title: String,
    pub author: String,
    pub draft: bool,
    pub state: PrState,
    pub head: String,
    pub ci: PrCI,
    pub review: PrReview,
    pub merge: PrMerge,
    #[serde(default)]
    pub cancelled_checks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct IssueSummary {
    pub repo: String,
    pub number: i64,
    pub url: String,
    pub title: String,
    pub author: String,
    pub state: IssueState,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub assignees: Vec<String>,
    #[serde(default)]
    pub milestone: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PrComment {
    pub author: String,
    pub body: String,
    pub url: String,
    pub outside: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PrPush {
    pub before: String,
    pub after: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubItem {
    pub repo: String,
    pub number: i64,
    pub kind: GitHubKind,
    pub action: GitHubAction,
    pub actor: String,
    pub author: String,
    pub url: String,
    pub detail: String,
    pub text: String,
    pub outside: bool,
}

impl GitHubItem {
    pub fn new(action: GitHubAction) -> Self {
        Self {
            repo: String::new(),
            number: 0,
            kind: GitHubKind::Pr,
            action,
            actor: String::new(),
            author: String::new(),
            url: String::new(),
            detail: String::new(),
            text: String::new(),
            outside: false,
        }
    }

    pub fn is_room_event(&self) -> bool {
        matches!(
            self.action,
            GitHubAction::Opened
                | GitHubAction::Merged
                | GitHubAction::Closed
                | GitHubAction::Commented
                | GitHubAction::ReviewCommented
                | GitHubAction::Reviewed
                | GitHubAction::Labeled
                | GitHubAction::Unlabeled
                | GitHubAction::Mentioned
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PrChange {
    pub pr: PrSummary,
    #[serde(default)]
    pub kinds: Vec<PrChangeKind>,
    #[serde(default)]
    pub own_kinds: Vec<PrChangeKind>,
    #[serde(default)]
    pub failed_checks: Vec<String>,
    pub outside: bool,
    #[serde(default)]
    pub push: Option<PrPush>,
    #[serde(default)]
    pub actions: Vec<GitHubItem>,
    #[serde(default)]
    pub comments: Vec<PrComment>,
    #[serde(default)]
    pub more_comments: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct IssueChange {
    pub issue: IssueSummary,
    #[serde(default)]
    pub kinds: Vec<PrChangeKind>,
    pub outside: bool,
    #[serde(default)]
    pub actions: Vec<GitHubItem>,
    #[serde(default)]
    pub comments: Vec<PrComment>,
    #[serde(default)]
    pub more_comments: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PrChanged {
    #[serde(default)]
    pub changes: Vec<PrChange>,
    #[serde(default)]
    pub issues: Vec<IssueChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct IssueChanged {
    #[serde(default)]
    pub changes: Vec<IssueChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ItemMeta {
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub assignees: Vec<String>,
    #[serde(default)]
    pub milestone: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub edited_by: String,
    #[serde(default)]
    pub recheck: bool,
    #[serde(default)]
    pub head_at: i64,
    #[serde(default)]
    pub cancelled_checks: Vec<String>,
    #[serde(default)]
    pub waiting: Vec<GitHubItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TrackedPr {
    pub pr: PrSummary,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub head_repo: String,
    #[serde(default)]
    pub head_branch: String,
    #[serde(default)]
    pub ci_told: String,
    #[serde(default)]
    pub seen_reviews: i64,
    #[serde(default)]
    pub own_wake_at: i64,
    #[serde(default)]
    pub meta_wake_at: i64,
    #[serde(default)]
    pub baseline: bool,
    #[serde(default)]
    pub meta: ItemMeta,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TrackedIssue {
    pub issue: IssueSummary,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub own_wake_at: i64,
    #[serde(default)]
    pub meta_wake_at: i64,
    #[serde(default)]
    pub baseline: bool,
    #[serde(default)]
    pub meta: ItemMeta,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FeedItem {
    pub number: i64,
    pub kind: GitHubKind,
    pub url: String,
    pub title: String,
    pub author: String,
    pub draft: bool,
    pub state: String,
    pub meta: ItemMeta,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FeedCursor {
    #[serde(default)]
    pub at_ms: i64,
    #[serde(default)]
    pub start_ms: i64,
    #[serde(default)]
    pub seen: BTreeMap<String, i64>,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub head: String,
    #[serde(default)]
    pub next_page: String,
    #[serde(default)]
    pub census_rooms: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GitHubFeed {
    pub repo: String,
    pub feed: String,
    #[serde(default)]
    pub etag: String,
    #[serde(default)]
    pub cursor: FeedCursor,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ListedHead {
    pub sha: String,
    pub seen_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RepoState {
    pub registration: String,
    pub head: String,
    #[serde(default)]
    pub unsettled: Vec<ListedHead>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RepoHead {
    pub repo: String,
    pub head: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CiRun {
    pub name: String,
    pub conclusion: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MainCI {
    pub repo: String,
    pub branch: String,
    pub head: String,
    pub result: PrCI,
    #[serde(default)]
    pub runs: Vec<CiRun>,
    #[serde(default)]
    pub runs_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Review {
    pub id: i64,
    pub author: String,
    pub body: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Observed {
    pub own_review: bool,
    pub number: i64,
    pub state: PrState,
    pub head: String,
    pub head_repo: String,
    #[serde(default)]
    pub head_branch: String,
    pub review: PrReview,
    pub ci: PrCI,
    pub merge: PrMerge,
    #[serde(default)]
    pub failed_checks: Vec<String>,
    #[serde(default)]
    pub reviews: Vec<Review>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Pull {
    pub repo: String,
    pub head_repo: String,
    pub head_branch: String,
    pub number: i64,
    pub url: String,
    pub title: String,
    pub author: String,
    pub draft: bool,
    pub state: PrState,
    pub head: String,
    pub meta: ItemMeta,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CommitCI {
    pub result: PrCI,
    #[serde(default)]
    pub runs: Vec<CiRun>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PrUpdate {
    pub pr: PrSummary,
    pub was: PrState,
    pub head_repo: String,
    #[serde(default)]
    pub head_branch: String,
    pub ci_told: String,
    pub seen_reviews: i64,
    pub own_wake_at: i64,
    pub meta_wake_at: i64,
    pub meta: ItemMeta,
    pub change: Option<PrChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct IssueUpdate {
    pub issue: IssueSummary,
    pub was: IssueState,
    pub own_wake_at: i64,
    pub meta_wake_at: i64,
    pub meta: ItemMeta,
    pub change: Option<IssueChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RoomPrWatch {
    pub room: String,
    pub repo: String,
    pub census_at: i64,
    #[serde(default)]
    pub rows: BTreeMap<i64, TrackedPr>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RoomPrPass {
    pub room: String,
    pub repo: String,
    pub census_complete: bool,
    #[serde(default)]
    pub rows: Vec<TrackedPr>,
    #[serde(default)]
    pub changes: Vec<PrChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GitHubPass {
    #[serde(default)]
    pub registrations: BTreeMap<String, String>,
    #[serde(default)]
    pub room_prs: Vec<RoomPrPass>,
    #[serde(default)]
    pub prs: Vec<PrUpdate>,
    #[serde(default)]
    pub issues: Vec<IssueUpdate>,
    #[serde(default)]
    pub heads: Vec<RepoHead>,
    #[serde(default)]
    pub main_cis: Vec<MainCI>,
    #[serde(default)]
    pub feeds: Vec<GitHubFeed>,
    #[serde(default)]
    pub items: Vec<GitHubItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CiFinished {
    pub repo: String,
    pub number: i64,
    pub head: String,
    pub url: String,
    pub result: PrCI,
    #[serde(default)]
    pub session: String,
}
