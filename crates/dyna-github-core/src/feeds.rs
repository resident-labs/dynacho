use std::collections::BTreeMap;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::ci::{GqlAuthor, login};
use crate::error::GitHubError;
use crate::excerpt::shorten;
use crate::time::{MENTION_GAP_MS, parse_rfc3339_ms};
use crate::types::{FeedItem, GitHubAction, GitHubFeed, GitHubItem, GitHubKind, ItemMeta};

pub const MAX_FEED_PAGES: usize = 34;
pub const FEED_MAIN: &str = "main";
pub const FEED_ROOM_RECOVERY: &str = "room_pr_recovery";
pub const ROOM_PR_CENSUS_FEED: &str = "room_pr_census";

pub type FeedParser = fn(&[u8], &str, &str) -> Result<Vec<FeedEntry>, GitHubError>;

pub struct ListFeed {
    pub name: &'static str,
    pub path_suffix: &'static str,
    pub parse: FeedParser,
}

pub const LIST_FEEDS: [ListFeed; 4] = [
    ListFeed {
        name: "issues",
        path_suffix: "/issues?state=all&sort=updated&direction=desc&per_page=30",
        parse: parse_issues,
    },
    ListFeed {
        name: "comments",
        path_suffix: "/issues/comments?sort=updated&direction=desc&per_page=30",
        parse: parse_issue_comments,
    },
    ListFeed {
        name: "review_comments",
        path_suffix: "/pulls/comments?sort=updated&direction=desc&per_page=30",
        parse: parse_review_comments,
    },
    ListFeed {
        name: "events",
        path_suffix: "/issues/events?per_page=30",
        parse: parse_events,
    },
];

#[derive(Debug, Clone)]
pub struct FeedEntry {
    pub key: String,
    pub born_ms: i64,
    pub listed_ms: i64,
    pub item: Option<GitHubItem>,
    pub seen: Option<FeedItem>,
}

#[derive(Debug, Clone, Default)]
pub struct Probe {
    pub items: Vec<GitHubItem>,
    pub seen: BTreeMap<i64, FeedItem>,
    pub feeds: Vec<GitHubFeed>,
    pub branch: String,
    pub main: String,
    pub moved: bool,
    pub gap_from_ms: i64,
    pub degraded: Vec<String>,
    pub resync: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RestLabel {
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RestMilestone {
    #[serde(default)]
    pub title: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RestPullRef {
    #[serde(default)]
    pub merged_at: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RestItem {
    #[serde(default)]
    pub number: i64,
    #[serde(default)]
    pub html_url: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub user: Option<GqlAuthor>,
    #[serde(default)]
    pub labels: Vec<RestLabel>,
    #[serde(default)]
    pub assignees: Vec<GqlAuthor>,
    #[serde(default)]
    pub milestone: Option<RestMilestone>,
    #[serde(default)]
    pub pull_request: Option<RestPullRef>,
    #[serde(default)]
    pub repository_url: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

impl RestItem {
    pub fn feed_item(&self) -> FeedItem {
        let kind = if self.pull_request.is_some() {
            GitHubKind::Pr
        } else {
            GitHubKind::Issue
        };
        let body = self.body.as_deref().unwrap_or("");
        let digest = Sha256::digest(body.as_bytes());
        let mut labels: Vec<String> = self.labels.iter().map(|l| l.name.clone()).collect();
        let mut assignees: Vec<String> = self.assignees.iter().map(|a| a.login.clone()).collect();
        labels.sort();
        assignees.sort();
        let milestone = self
            .milestone
            .as_ref()
            .map_or_else(String::new, |m| m.title.clone());
        FeedItem {
            number: self.number,
            kind,
            url: self.html_url.clone(),
            title: self.title.clone(),
            author: login(self.user.as_ref()).to_string(),
            draft: self.draft,
            state: self.state.clone(),
            meta: ItemMeta {
                labels,
                assignees,
                milestone,
                body: hex_lower(&digest[..8]),
                ..ItemMeta::default()
            },
        }
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}

pub fn parse_issues(data: &[u8], repo: &str, viewer: &str) -> Result<Vec<FeedEntry>, GitHubError> {
    let items: Vec<RestItem> =
        serde_json::from_slice(data).map_err(|e| GitHubError::FeedParse {
            feed: "issues".to_string(),
            message: e.to_string(),
        })?;
    let mut entries = Vec::with_capacity(items.len() * 2);
    for raw in items {
        let seen = raw.feed_item();
        let created_ms = parse_rfc3339_ms(&raw.created_at).unwrap_or(0);
        let updated_ms = parse_rfc3339_ms(&raw.updated_at).unwrap_or(0);
        let opened = GitHubItem {
            repo: repo.to_string(),
            number: raw.number,
            kind: seen.kind,
            action: GitHubAction::Opened,
            actor: seen.author.clone(),
            author: seen.author.clone(),
            url: raw.html_url.clone(),
            detail: raw.title.clone(),
            text: shorten(raw.body.as_deref().unwrap_or("")),
            outside: seen.author != viewer,
        };
        entries.push(FeedEntry {
            key: format!("{}@{}", raw.number, updated_ms.div_euclid(1_000)),
            born_ms: updated_ms,
            listed_ms: updated_ms,
            item: None,
            seen: Some(seen),
        });
        entries.push(FeedEntry {
            key: format!("#{}", raw.number),
            born_ms: created_ms,
            listed_ms: updated_ms,
            item: Some(opened),
            seen: None,
        });
    }
    Ok(entries)
}

#[derive(Deserialize)]
struct RestComment {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    issue_url: String,
    #[serde(default)]
    pull_request_url: String,
    #[serde(default)]
    user: Option<GqlAuthor>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
}

pub fn parse_issue_comments(
    data: &[u8],
    repo: &str,
    viewer: &str,
) -> Result<Vec<FeedEntry>, GitHubError> {
    parse_comments_with_action(GitHubAction::Commented, "comments", data, repo, viewer)
}

pub fn parse_review_comments(
    data: &[u8],
    repo: &str,
    viewer: &str,
) -> Result<Vec<FeedEntry>, GitHubError> {
    parse_comments_with_action(
        GitHubAction::ReviewCommented,
        "review_comments",
        data,
        repo,
        viewer,
    )
}

pub fn parse_comments_with_action(
    action: GitHubAction,
    feed_name: &str,
    data: &[u8],
    repo: &str,
    viewer: &str,
) -> Result<Vec<FeedEntry>, GitHubError> {
    let comments: Vec<RestComment> =
        serde_json::from_slice(data).map_err(|e| GitHubError::FeedParse {
            feed: feed_name.to_string(),
            message: e.to_string(),
        })?;
    let mut entries = Vec::with_capacity(comments.len());
    for comment in comments {
        let combined = format!("{}{}", comment.issue_url, comment.pull_request_url);
        let number = combined
            .rsplit('/')
            .next()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let author = login(comment.user.as_ref()).to_string();
        let kind = if comment.html_url.contains("/pull/") {
            GitHubKind::Pr
        } else {
            GitHubKind::Issue
        };
        let item = GitHubItem {
            repo: repo.to_string(),
            number,
            kind,
            action,
            actor: author.clone(),
            author: String::new(),
            url: comment.html_url,
            detail: String::new(),
            text: shorten(comment.body.as_deref().unwrap_or("")),
            outside: author != viewer,
        };
        entries.push(FeedEntry {
            key: comment.id.to_string(),
            born_ms: parse_rfc3339_ms(&comment.created_at).unwrap_or(0),
            listed_ms: parse_rfc3339_ms(&comment.updated_at).unwrap_or(0),
            item: Some(item),
            seen: None,
        });
    }
    Ok(entries)
}

#[derive(Default, Deserialize)]
struct RestTeam {
    #[serde(default)]
    slug: String,
}

#[derive(Default, Deserialize)]
struct RestRename {
    #[serde(default)]
    to: String,
}

#[derive(Deserialize)]
struct RestEvent {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    event: String,
    #[serde(default)]
    actor: Option<GqlAuthor>,
    #[serde(default)]
    assigner: Option<GqlAuthor>,
    #[serde(default)]
    assignee: Option<GqlAuthor>,
    #[serde(default)]
    review_requester: Option<GqlAuthor>,
    #[serde(default)]
    requested_reviewer: Option<GqlAuthor>,
    #[serde(default)]
    requested_team: Option<RestTeam>,
    #[serde(default)]
    label: Option<RestLabel>,
    #[serde(default)]
    milestone: Option<RestMilestone>,
    #[serde(default)]
    rename: Option<RestRename>,
    #[serde(default)]
    issue: RestItem,
    #[serde(default)]
    created_at: String,
}

pub fn parse_events(data: &[u8], repo: &str, viewer: &str) -> Result<Vec<FeedEntry>, GitHubError> {
    let events: Vec<RestEvent> =
        serde_json::from_slice(data).map_err(|e| GitHubError::FeedParse {
            feed: "events".to_string(),
            message: e.to_string(),
        })?;
    let mut entries = Vec::with_capacity(events.len());
    for event in events {
        let born_ms = parse_rfc3339_ms(&event.created_at).unwrap_or(0);
        let item = parse_event_item(&event, repo, viewer);
        entries.push(FeedEntry {
            key: event.id.to_string(),
            born_ms,
            listed_ms: born_ms,
            item,
            seen: None,
        });
    }
    Ok(entries)
}

fn parse_event_item(event: &RestEvent, repo: &str, viewer: &str) -> Option<GitHubItem> {
    let action = GitHubAction::from_event_name(&event.event)?;
    let merged = event
        .issue
        .pull_request
        .as_ref()
        .is_some_and(|pr| pr.merged_at.is_some());
    let other_mention = event.event == "mentioned" && login(event.actor.as_ref()) != viewer;
    if other_mention || (action == GitHubAction::Closed && merged) {
        return None;
    }
    let seen = event.issue.feed_item();
    let actor = first_non_empty(&[
        event.review_requester.as_ref().map(|a| a.login.as_str()),
        event.assigner.as_ref().map(|a| a.login.as_str()),
        Some(login(event.actor.as_ref())),
    ]);
    let detail = first_non_empty(&[
        event.label.as_ref().map(|l| l.name.as_str()),
        event.milestone.as_ref().map(|m| m.title.as_str()),
        event.rename.as_ref().map(|r| r.to.as_str()),
        event.assignee.as_ref().map(|a| a.login.as_str()),
        event.requested_reviewer.as_ref().map(|a| a.login.as_str()),
        event.requested_team.as_ref().map(|t| t.slug.as_str()),
    ]);
    Some(GitHubItem {
        repo: repo.to_string(),
        number: event.issue.number,
        kind: seen.kind,
        action,
        actor: actor.clone(),
        author: seen.author,
        url: seen.url,
        detail,
        text: String::new(),
        outside: actor != viewer,
    })
}

fn first_non_empty(candidates: &[Option<&str>]) -> String {
    for candidate in candidates.iter().flatten() {
        if !candidate.is_empty() {
            return (*candidate).to_string();
        }
    }
    String::new()
}

pub fn mentioned_by(fresh: &[FeedEntry], mention: &GitHubItem, at_ms: i64) -> String {
    for line in fresh.iter().rev() {
        let Some(item) = line.item.as_ref() else {
            continue;
        };
        let is_comment = matches!(
            item.action,
            GitHubAction::Commented | GitHubAction::ReviewCommented
        );
        if is_comment && item.number == mention.number && (line.born_ms - at_ms).abs() <= MENTION_GAP_MS
        {
            return item.actor.clone();
        }
    }
    mention.author.clone()
}

pub fn next_page(link: &str) -> String {
    for part in link.split(',') {
        let Some((target, rel)) = part.split_once(';') else {
            continue;
        };
        if !rel.contains("rel=\"next\"") {
            continue;
        }
        let raw = target.trim().trim_matches(['<', '>']);
        if let Some(uri) = request_uri(raw) {
            return uri;
        }
    }
    String::new()
}

fn request_uri(raw: &str) -> Option<String> {
    if raw.starts_with('/') {
        return Some(raw.to_string());
    }
    let after_scheme = raw.split_once("://").map_or(raw, |(_, rest)| rest);
    let slash = after_scheme.find('/')?;
    Some(after_scheme[slash..].to_string())
}
