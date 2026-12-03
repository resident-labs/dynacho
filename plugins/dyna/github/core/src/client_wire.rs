use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::ci::{
    CiRule, GqlAuthor, GqlRollup, GqlSuites, dispatched, null_default, summarize_ci,
};
use crate::error::GitHubError;
use crate::feeds::{FeedEntry, Probe, RestItem, mentioned_by};
use crate::time::{FEED_OVERLAP_MS, SECOND_MS};
use crate::types::{CiRun, CommitCI, GitHubAction, GitHubFeed};

pub(crate) struct FeedRead {
    pub(crate) row: GitHubFeed,
    pub(crate) fresh: Vec<FeedEntry>,
    pub(crate) moved: bool,
    pub(crate) gap: bool,
}

pub(crate) fn walk_lower_bound(row: Option<&GitHubFeed>) -> i64 {
    let Some(row) = row else {
        return -FEED_OVERLAP_MS;
    };
    let mut from = row.cursor.at_ms - FEED_OVERLAP_MS;
    if row.cursor.start_ms != 0 {
        let start = row.cursor.start_ms + SECOND_MS;
        if start > from {
            from = start;
        }
    }
    from
}

pub(crate) fn record_walk_entries(
    entries: &[FeedEntry],
    started: bool,
    from_ms: i64,
    read: &mut FeedRead,
) -> bool {
    let cursor = &mut read.row.cursor;
    for line in entries {
        if line.born_ms > cursor.at_ms {
            cursor.at_ms = line.born_ms;
        }
        if !started || line.born_ms < from_ms {
            continue;
        }
        if !cursor.seen.contains_key(&line.key) {
            read.fresh.push(line.clone());
            cursor
                .seen
                .insert(line.key.clone(), line.born_ms.div_euclid(1_000));
        }
    }
    if !started {
        cursor.start_ms = cursor.at_ms;
        return true;
    }
    entries.last().is_none_or(|last| last.listed_ms < from_ms)
}

pub(crate) fn finalize_probe_entries(mut fresh: Vec<FeedEntry>, viewer: &str, probe: &mut Probe) {
    fresh.reverse();
    fresh.sort_by_key(|entry| entry.born_ms);
    for line in &fresh {
        if let Some(seen) = &line.seen {
            probe.seen.insert(seen.number, seen.clone());
        }
    }
    for line in &fresh {
        let Some(mut item) = line.item.clone() else {
            continue;
        };
        if let Some(seen) = probe.seen.get(&item.number) {
            item.author = seen.author.clone();
        }
        if item.action == GitHubAction::Mentioned {
            item.actor = mentioned_by(&fresh, &item, line.born_ms);
            item.outside = item.actor != viewer;
        }
        probe.items.push(item);
    }
}

pub(crate) fn parse_commit_ci_node(raw: Option<&Value>) -> Result<GqlCommitCiNode, GitHubError> {
    let Some(raw) = raw else {
        return Ok(GqlCommitCiNode::default());
    };
    if raw.is_null() {
        return Ok(GqlCommitCiNode::default());
    }
    serde_json::from_value(raw.clone()).map_err(|e| GitHubError::Decode(e.to_string()))
}

pub(crate) fn build_commit_ci(mut commit: GqlCommitCiNode, now_ms: i64) -> CommitCI {
    let orig_suites = commit.check_suites.nodes.len();
    commit
        .check_suites
        .nodes
        .retain(|s| s.workflow_run.as_ref().is_none_or(|r| !dispatched(&r.event)));
    let dropped_suites = orig_suites - commit.check_suites.nodes.len();
    commit.check_suites.total_count = commit
        .check_suites
        .total_count
        .saturating_sub(dropped_suites);
    if let Some(rollup) = commit.status_check_rollup.as_mut() {
        let orig_nodes = rollup.contexts.nodes.len();
        rollup.contexts.nodes.retain(|c| {
            c.check_suite
                .workflow_run
                .as_ref()
                .is_none_or(|r| !dispatched(&r.event))
        });
        let dropped = orig_nodes - rollup.contexts.nodes.len();
        rollup.contexts.total_count = rollup.contexts.total_count.saturating_sub(dropped);
        if rollup.contexts.nodes.is_empty() && !rollup.contexts.page_info.has_next_page {
            commit.status_check_rollup = None;
        }
    }
    let (result, _) = summarize_ci(
        commit.status_check_rollup.as_ref(),
        &commit.check_suites,
        CiRule::MainHead,
        0,
        now_ms,
    );
    let mut read = CommitCI {
        result,
        runs: Vec::new(),
        truncated: false,
    };
    if let Some(rollup) = commit.status_check_rollup {
        read.truncated = rollup.contexts.page_info.has_next_page
            || rollup.contexts.total_count > rollup.contexts.nodes.len();
        for check in rollup.contexts.nodes {
            let run = if check.typename == "StatusContext" {
                CiRun {
                    name: check.context,
                    conclusion: check.state,
                    url: check.target_url,
                }
            } else {
                CiRun {
                    name: check.name,
                    conclusion: check.conclusion,
                    url: check.details_url,
                }
            };
            read.runs.push(run);
        }
    }
    read
}

pub fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    valid_part(owner) && valid_part(name)
}

fn valid_part(part: &str) -> bool {
    if part.is_empty() || part == "." || part == ".." {
        return false;
    }
    part.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(crate) fn split_repo(repo: &str) -> Result<(&str, &str), GitHubError> {
    if !valid_repo(repo) {
        return Err(GitHubError::InvalidRepo(repo.to_string()));
    }
    repo.split_once('/')
        .ok_or_else(|| GitHubError::InvalidRepo(repo.to_string()))
}

pub(crate) fn repo_vars(owner: &str, name: &str) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    vars.insert("owner".to_string(), owner.to_string());
    vars.insert("name".to_string(), name.to_string());
    vars
}

pub fn header_value<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

#[derive(Deserialize)]
pub(crate) struct RestRepoFullName {
    #[serde(default)]
    pub(crate) full_name: String,
}

#[derive(Deserialize)]
pub(crate) struct RestPullHead {
    #[serde(default)]
    pub(crate) sha: String,
    #[serde(rename = "ref", default)]
    pub(crate) ref_name: String,
    #[serde(default)]
    pub(crate) repo: Option<RestRepoFullName>,
}

#[derive(Deserialize)]
pub(crate) struct RestPullBase {
    pub(crate) repo: RestRepoFullName,
}

#[derive(Deserialize)]
pub(crate) struct RestPullPayload {
    #[serde(flatten)]
    pub(crate) item: RestItem,
    #[serde(default)]
    pub(crate) merged: bool,
    pub(crate) head: RestPullHead,
    pub(crate) base: RestPullBase,
}

#[derive(Default, Deserialize)]
pub(crate) struct GqlData {
    #[serde(default)]
    pub(crate) viewer: Option<GqlAuthor>,
    #[serde(default)]
    pub(crate) repository: Option<BTreeMap<String, Value>>,
}

#[derive(Default, Deserialize)]
pub(crate) struct GqlError {
    #[serde(rename = "type", default)]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) message: String,
}

#[derive(Default, Deserialize)]
pub(crate) struct GqlResponse {
    #[serde(default, deserialize_with = "null_default")]
    pub(crate) data: GqlData,
    #[serde(default)]
    pub(crate) errors: Vec<GqlError>,
}

#[derive(Default, Deserialize)]
pub(crate) struct GqlCommitCiNode {
    #[serde(rename = "checkSuites", default)]
    pub(crate) check_suites: GqlSuites,
    #[serde(rename = "statusCheckRollup", default)]
    pub(crate) status_check_rollup: Option<GqlRollup>,
}

#[derive(Deserialize)]
pub(crate) struct RefPullsList {
    pub(crate) nodes: Option<Vec<Value>>,
}

#[derive(Deserialize)]
pub(crate) struct RefPullsAnswer {
    #[serde(rename = "associatedPullRequests")]
    pub(crate) associated_pull_requests: RefPullsList,
}

#[derive(Deserialize)]
pub(crate) struct RepoDefaultBranch {
    #[serde(default)]
    pub(crate) default_branch: String,
}

#[derive(Deserialize)]
pub(crate) struct GitRefObject {
    #[serde(default)]
    pub(crate) sha: String,
}

#[derive(Deserialize)]
pub(crate) struct GitRefResponse {
    pub(crate) object: GitRefObject,
}
