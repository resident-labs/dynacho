#![forbid(unsafe_code)]

pub mod ci;
pub mod client;
mod client_wire;
pub mod compare;
pub mod error;
pub mod excerpt;
pub mod feeds;
pub mod git_http;
pub mod outside;
pub mod poller;
pub mod render;
pub mod room_prs;
pub mod time;
pub mod types;

#[cfg(test)]
mod tests;

pub use ci::{
    CiRule, GqlAuthor, GqlPull, GqlRollup, GqlSuites, agent_wrote, dispatched, login,
    summarize_ci, summarize_contexts, verdict_line,
};
pub use client::{
    BoxFuture, GitHubClient, HttpRequest, HttpResponse, HttpTransport, SharedClientState,
    valid_repo,
};
pub use compare::{
    CompareContext, MAX_CHECKS, MAX_COMMENTS, Reading, compare_issue, compare_pr, needs_read,
    reopens, sift, within_gap,
};
pub use error::GitHubError;
pub use excerpt::{MAX_COMMENT_TEXT, shorten};
pub use feeds::{
    FEED_MAIN, FEED_ROOM_RECOVERY, FeedEntry, LIST_FEEDS, MAX_FEED_PAGES, Probe,
    ROOM_PR_CENSUS_FEED, RestItem, mentioned_by, next_page, parse_comments_with_action,
    parse_events, parse_issue_comments, parse_issues, parse_review_comments,
};
pub use outside::{OutsideOrigin, wrap_outside};
pub use poller::{PollStore, Poller, RepoFeedsMap, SharedPollerState};
pub use render::{
    render_ci_finished, render_git_main_ci_finished, render_git_main_updated, render_github_item,
    render_issue_changed, render_issue_closed, render_pr_changed, render_pr_closed,
    render_pr_merged, render_pr_opened,
};
pub use room_prs::{RoomPrsInput, RoomPrsResult, poll_room_prs};
pub use time::{
    CI_GRACE_MS, FEED_OVERLAP_MS, GHOST_SUITE_AGE_MS, HOUR_MS, LOW_QUOTA_WAIT_MS, MENTION_GAP_MS,
    MINUTE_MS, OWN_WAKE_GAP_MS, POLL_EVERY_MS, SECOND_MS, format_rfc3339_ms, parse_rfc3339_ms,
    ymd_ms,
};
pub use types::{
    CiFinished, CiRun, CommitCI, FeedCursor, FeedItem, GitHubAction, GitHubFeed, GitHubItem,
    GitHubKind, GitHubPass, HEADS_KEPT, IssueChange, IssueChanged, IssueState, IssueSummary,
    IssueUpdate, ItemMeta, ListedHead, MainCI, Observed, PrCI, PrChange, PrChangeKind, PrChanged,
    PrComment, PrMerge, PrPush, PrReview, PrState, PrSummary, PrUpdate, Pull, RepoHead, RepoState,
    Review, RoomPrPass, RoomPrWatch, TrackedIssue, TrackedPr,
};
