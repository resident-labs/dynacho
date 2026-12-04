use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, RwLock};

use dyna_github_core::{
    GitHubClient, IssueState, IssueSummary, ItemMeta, OutsideOrigin, Poller, PrState, PrSummary,
    RoomPrWatch, SharedClientState, SharedPollerState, TrackedIssue, TrackedPr, valid_repo,
    wrap_outside,
};
use nacho_contracts::topics;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::gate_read::quota_guard;
use crate::host::{Host, HostError};
use crate::integrations::{flush_effects, hold_issue, hold_pr, release_hold};
use crate::manifest::{KEY_ISSUES, KEY_PRS, KEY_REPOS, KEY_ROOM_WATCHES, item_key};
use crate::store::{
    PluginPollStore, RegisteredRepo, SharedPollStore, load_issues, load_poll_status, load_prs,
    load_repos, load_room_watches, modify, put_kv, save_poll_status,
};
use crate::transport::NachoGitHubTransport;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitIdentity {
    pub name: String,
    pub email: String,
}

#[derive(Default)]
pub struct PluginState {
    pub(crate) token: Arc<RwLock<String>>,
    pub(crate) client_state: SharedClientState,
    pub(crate) poller_state: SharedPollerState,
    pub(crate) api_base: Option<String>,
    pub(crate) git_base_url: RwLock<Option<String>>,
    pub(crate) git_identity: RwLock<Option<GitIdentity>>,
    pub(crate) default_branches: Mutex<BTreeMap<String, String>>,
}

impl PluginState {
    #[cfg(any(feature = "native", test))]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_git_base_url(&self, url: Option<String>) {
        let normalized = url
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty());
        *self.git_base_url.write().unwrap_or_else(|e| e.into_inner()) = normalized;
    }

    pub(crate) fn git_base_url(&self) -> Option<String> {
        self.git_base_url
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn cached_git_identity(&self) -> Option<GitIdentity> {
        self.git_identity
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn set_cached_git_identity(&self, identity: GitIdentity) {
        *self.git_identity.write().unwrap_or_else(|e| e.into_inner()) = Some(identity);
    }

    pub(crate) fn cached_default_branch(&self, repo: &str) -> Option<String> {
        self.default_branches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(repo)
            .cloned()
    }

    pub(crate) fn set_cached_default_branch(&self, repo: &str, branch: String) {
        self.default_branches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(repo.to_owned(), branch);
    }

    pub(crate) fn clear_token(&self) {
        self.token
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        *self.git_identity.write().unwrap_or_else(|e| e.into_inner()) = None;
        self.client_state.clear_viewer();
    }

    pub(crate) fn viewer(&self) -> String {
        self.client_state.viewer()
    }

    pub(crate) fn transport(&self, host: Arc<dyn Host>) -> NachoGitHubTransport {
        let transport = NachoGitHubTransport::new(host, self.api_base.clone());
        let cached = self
            .token
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if !cached.is_empty() {
            transport.set_cached_token(cached);
        }
        transport
    }

    pub(crate) fn client(
        &self,
        host: Arc<dyn Host>,
    ) -> (NachoGitHubTransport, GitHubClient<NachoGitHubTransport>) {
        let transport = self.transport(host);
        let client = GitHubClient::with_state("", transport.clone(), self.client_state.clone());
        (transport, client)
    }

    pub(crate) fn sync_token_from(&self, transport: &NachoGitHubTransport) {
        let tok = transport.current_token();
        if !tok.is_empty() {
            *self.token.write().unwrap_or_else(|e| e.into_inner()) = tok;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Principal {
    Owner,
    Session {
        session_id: String,
        room_id: String,
    },
}

impl Principal {
    pub(crate) fn is_session(&self) -> bool {
        matches!(self, Self::Session { .. })
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct PrTrackReq {
    #[serde(default)]
    pub repo: String,
    pub number: i64,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub room_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PrTrackRes {
    pub pr: PrSummary,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub head_branch: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct PrUntrackReq {
    #[serde(default)]
    pub repo: String,
    pub number: i64,
    #[serde(default)]
    pub managed_sessions: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct PrStatusReq {
    #[serde(default)]
    pub repo: String,
    pub number: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PrStatusRes {
    pub pr: PrSummary,
    pub session_id: String,
    pub head_repo: String,
    pub head_branch: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct PrListReq {
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PrListRes {
    pub prs: Vec<PrSummary>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct IssueTrackReq {
    #[serde(default)]
    pub repo: String,
    pub number: i64,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub room_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct IssueTrackRes {
    pub issue: IssueSummary,
    #[serde(default)]
    pub session_id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct IssueUntrackReq {
    #[serde(default)]
    pub repo: String,
    pub number: i64,
    #[serde(default)]
    pub managed_sessions: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct IssueStatusReq {
    #[serde(default)]
    pub repo: String,
    pub number: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct IssueStatusRes {
    pub issue: IssueSummary,
    pub session_id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct IssueListReq {
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct IssueListRes {
    pub issues: Vec<IssueSummary>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RegisterRepoReq {
    pub repo: String,
    pub room_id: String,
    #[serde(default)]
    pub pr_events: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SetRepoPrEventsReq {
    pub repo: String,
    #[serde(default)]
    pub room_id: String,
    pub pr_events: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct UnregisterRepoReq {
    pub repo: String,
    #[serde(default)]
    pub room_id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct ListReposReq {
    #[serde(default)]
    pub room_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RoomRepoInfo {
    pub repo: String,
    pub room_id: String,
    pub pr_events: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ListReposRes {
    pub repos: Vec<RoomRepoInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PollStatusRes {
    pub statuses: BTreeMap<String, String>,
}

pub(crate) fn text_writer<'a>(author: &'a str, viewer: &str, meta: &'a ItemMeta) -> &'a str {
    if author != viewer {
        author
    } else {
        meta.edited_by.as_str()
    }
}

pub(crate) fn pr_for(is_session: bool, row: &TrackedPr, viewer: &str) -> PrSummary {
    let mut summary = row.pr.clone();
    let writer = text_writer(&summary.author, viewer, &row.meta);
    let title_origin = if is_session && !summary.author.is_empty() && !writer.is_empty() {
        OutsideOrigin::GitHub(writer.to_owned())
    } else {
        OutsideOrigin::Trusted
    };
    summary.title = wrap_outside(&title_origin, &summary.title);
    if is_session && row.head_repo != summary.repo && summary.author != viewer {
        let origin = OutsideOrigin::GitHub(summary.author.clone());
        summary.cancelled_checks = summary
            .cancelled_checks
            .iter()
            .map(|name| wrap_outside(&origin, name))
            .collect();
    }
    summary
}

pub(crate) fn issue_for(is_session: bool, row: &TrackedIssue, viewer: &str) -> IssueSummary {
    let mut summary = row.issue.clone();
    let writer = text_writer(&summary.author, viewer, &row.meta);
    let origin = if is_session && !writer.is_empty() {
        OutsideOrigin::GitHub(writer.to_owned())
    } else {
        OutsideOrigin::Trusted
    };
    summary.title = wrap_outside(&origin, &summary.title);
    if !summary.milestone.is_empty() {
        summary.milestone = wrap_outside(&origin, &summary.milestone);
    }
    if origin != OutsideOrigin::Trusted && !summary.labels.is_empty() {
        summary.labels = vec![wrap_outside(&origin, &summary.labels.join(", "))];
    }
    summary
}

fn validate_repo_and_number(repo: &str, number: i64) -> Result<(), HostError> {
    if number <= 0 {
        return Err(HostError::new("invalid", "number must be positive"));
    }
    if !valid_repo(repo) {
        return Err(HostError::new("invalid", "repo must be owner/name"));
    }
    Ok(())
}

fn resolve_tracker(
    principal: &Principal,
    req_session: &str,
    req_room: &str,
) -> Result<(String, String), HostError> {
    match principal {
        Principal::Session {
            session_id,
            room_id,
        } => {
            if (!req_session.is_empty() && req_session != session_id)
                || (!req_room.is_empty() && req_room != room_id)
            {
                return Err(HostError::new("forbidden", "cannot act for another session or room"));
            }
            Ok((session_id.clone(), room_id.clone()))
        }
        Principal::Owner => {
            if req_session.is_empty() && req_room.is_empty() {
                return Err(HostError::new("invalid", "name a room or a session"));
            }
            let session = if req_session.is_empty() {
                format!("root:{req_room}")
            } else {
                req_session.to_owned()
            };
            Ok((session, req_room.to_owned()))
        }
    }
}

fn check_room_access(principal: &Principal, item_room: &str) -> Result<(), HostError> {
    if let Principal::Session { room_id, .. } = principal
        && !item_room.is_empty()
        && item_room != room_id
    {
        return Err(HostError::new("forbidden", "item belongs to another room"));
    }
    Ok(())
}

fn check_untrack_authority(
    principal: &Principal,
    owner_session: &str,
    managed: &[String],
) -> Result<(), HostError> {
    let Principal::Session { session_id, .. } = principal else {
        return Ok(());
    };
    if session_id == owner_session || managed.iter().any(|s| s == owner_session) {
        return Ok(());
    }
    Err(HostError::new(
        "forbidden",
        format!(
            "session {owner_session} tracks it, and it is not under you; only it, a session above it or the owner untracks it"
        ),
    ))
}

pub(crate) async fn pr_track(
    state: &PluginState,
    host: Arc<dyn Host>,
    principal: &Principal,
    req: PrTrackReq,
) -> Result<PrTrackRes, HostError> {
    let (owner_session, owner_room) = resolve_tracker(principal, &req.session_id, &req.room_id)?;
    validate_repo_and_number(&req.repo, req.number)?;
    let pull = fetch_pull_for_track(state, &host, principal, &req.repo, req.number).await?;
    if principal.is_session() {
        ensure_pr_repo_in_room(host.as_ref(), &owner_room, &pull.repo, &pull.head_repo).await?;
    }
    let row = TrackedPr {
        pr: PrSummary {
            repo: pull.repo.clone(),
            number: req.number,
            url: pull.url.clone(),
            title: pull.title,
            author: pull.author,
            draft: pull.draft,
            state: pull.state,
            head: pull.head,
            ..PrSummary::default()
        },
        session_id: owner_session.clone(),
        room_id: owner_room,
        head_repo: pull.head_repo,
        head_branch: pull.head_branch,
        baseline: true,
        meta: pull.meta,
        ..TrackedPr::default()
    };
    insert_tracked_pr(host.as_ref(), row.clone()).await?;
    if row.pr.state == PrState::Open {
        let _ = hold_pr(host.as_ref(), &owner_session, &row.pr.repo, row.pr.number, &row.pr.url).await;
        let still_tracked = load_prs(host.as_ref())
            .await?
            .get(&item_key(&row.pr.repo, row.pr.number))
            .is_some_and(|r| r.session_id == owner_session);
        if !still_tracked {
            release_hold(host.as_ref(), &owner_session, "pr", &row.pr.repo, row.pr.number).await;
        }
    }
    Ok(PrTrackRes {
        pr: pr_for(principal.is_session(), &row, &state.viewer()),
        session_id: owner_session,
        head_branch: row.head_branch,
    })
}

async fn fetch_pull_for_track(
    state: &PluginState,
    host: &Arc<dyn Host>,
    principal: &Principal,
    repo: &str,
    number: i64,
) -> Result<dyna_github_core::Pull, HostError> {
    let (transport, client) = state.client(Arc::clone(host));
    if principal.is_session() {
        quota_guard(&client)?;
    }
    let pull = client.pull(repo, number).await.map_err(|err| {
        if err.is_not_found() {
            HostError::new("not_found", "GitHub has no such pull request")
        } else {
            HostError::new("unavailable", format!("GitHub did not answer: {err}"))
        }
    })?;
    state.sync_token_from(&transport);
    Ok(pull)
}

async fn ensure_pr_repo_in_room(
    host: &dyn Host,
    room_id: &str,
    repo: &str,
    head_repo: &str,
) -> Result<(), HostError> {
    let repos = load_repos(host).await?;
    let in_room = repos
        .values()
        .any(|r| r.room_id == room_id && (r.repo == repo || r.repo == head_repo));
    if !in_room {
        return Err(HostError::new(
            "forbidden",
            "neither repository of this pull request is in your room; the owner can track it for you",
        ));
    }
    Ok(())
}

async fn insert_tracked_pr<H: Host + ?Sized>(host: &H, row: TrackedPr) -> Result<(), HostError> {
    let key = item_key(&row.pr.repo, row.pr.number);
    modify(host, KEY_PRS, |prs: &mut BTreeMap<String, TrackedPr>| {
        if let Some(existing) = prs.get(&key) {
            return Err(HostError::new(
                "conflict",
                format!(
                    "session {} already tracks this pull request",
                    existing.session_id
                ),
            ));
        }
        prs.insert(key.clone(), row);
        Ok(())
    })
    .await
}

pub(crate) async fn pr_untrack(
    host: &dyn Host,
    principal: &Principal,
    req: PrUntrackReq,
) -> Result<(), HostError> {
    validate_repo_and_number(&req.repo, req.number)?;
    let key = item_key(&req.repo, req.number);
    let existing = modify(host, KEY_PRS, |prs: &mut BTreeMap<String, TrackedPr>| {
        let Some(existing) = prs.get(&key) else {
            return Err(HostError::new("not_found", "pull request is not tracked"));
        };
        check_room_access(principal, &existing.room_id)?;
        check_untrack_authority(principal, &existing.session_id, &req.managed_sessions)?;
        Ok(prs.remove(&key))
    })
    .await?;
    if let Some(existing) = existing {
        release_hold(host, &existing.session_id, "pr", &req.repo, req.number).await;
    }
    Ok(())
}

pub(crate) async fn pr_status(
    state: &PluginState,
    host: &dyn Host,
    principal: &Principal,
    req: PrStatusReq,
) -> Result<PrStatusRes, HostError> {
    validate_repo_and_number(&req.repo, req.number)?;
    let prs = load_prs(host).await?;
    let Some(row) = prs.get(&item_key(&req.repo, req.number)) else {
        return Err(HostError::new("not_found", "pull request is not tracked"));
    };
    check_room_access(principal, &row.room_id)?;
    Ok(PrStatusRes {
        pr: pr_for(principal.is_session(), row, &state.viewer()),
        session_id: row.session_id.clone(),
        head_repo: row.head_repo.clone(),
        head_branch: row.head_branch.clone(),
    })
}

pub(crate) async fn pr_list(
    state: &PluginState,
    host: &dyn Host,
    principal: &Principal,
    req: PrListReq,
) -> Result<PrListRes, HostError> {
    let target_room = resolve_list_room(principal, &req.room_id)?;
    let prs = load_prs(host).await?;
    let viewer = state.viewer();
    let list = prs
        .values()
        .filter(|row| target_room.is_empty() || row.room_id == target_room)
        .filter(|row| req.session_id.is_empty() || row.session_id == req.session_id)
        .filter(|row| req.all || row.pr.state == PrState::Open)
        .map(|row| pr_for(principal.is_session(), row, &viewer))
        .collect();
    Ok(PrListRes { prs: list })
}

fn resolve_list_room(principal: &Principal, req_room: &str) -> Result<String, HostError> {
    match principal {
        Principal::Owner => Ok(req_room.to_owned()),
        Principal::Session { room_id, .. } => {
            if !req_room.is_empty() && req_room != room_id {
                return Err(HostError::new("forbidden", "cannot list another room"));
            }
            Ok(room_id.clone())
        }
    }
}

pub(crate) async fn issue_track(
    state: &PluginState,
    host: Arc<dyn Host>,
    principal: &Principal,
    req: IssueTrackReq,
) -> Result<IssueTrackRes, HostError> {
    let (owner_session, owner_room) = resolve_tracker(principal, &req.session_id, &req.room_id)?;
    validate_repo_and_number(&req.repo, req.number)?;
    let existing_map = load_issues(host.as_ref()).await?;
    if let Some(held) = existing_map.get(&item_key(&req.repo, req.number))
        && held.session_id == owner_session
        && held.issue.state == IssueState::Open
    {
        return Ok(IssueTrackRes {
            issue: issue_for(principal.is_session(), held, &state.viewer()),
            session_id: owner_session,
        });
    }
    let (resolved_repo, seen) = fetch_issue_for_track(state, &host, &req.repo, req.number).await?;
    if principal.is_session() {
        ensure_issue_repo_in_room(host.as_ref(), &owner_room, &resolved_repo).await?;
    }
    let row = TrackedIssue {
        issue: IssueSummary {
            repo: resolved_repo.clone(),
            number: req.number,
            url: seen.url.clone(),
            title: seen.title,
            author: seen.author,
            state: IssueState::from_rest(&seen.state).unwrap_or(IssueState::Open),
            labels: seen.meta.labels.clone(),
            assignees: seen.meta.assignees.clone(),
            milestone: seen.meta.milestone.clone(),
        },
        session_id: owner_session.clone(),
        room_id: owner_room,
        baseline: true,
        meta: seen.meta,
        ..TrackedIssue::default()
    };
    insert_tracked_issue(host.as_ref(), row.clone()).await?;
    if row.issue.state == IssueState::Open {
        let _ = hold_issue(host.as_ref(), &owner_session, &row.issue.repo, row.issue.number, &row.issue.url).await;
        let still_tracked = load_issues(host.as_ref())
            .await?
            .get(&item_key(&row.issue.repo, row.issue.number))
            .is_some_and(|r| r.session_id == owner_session);
        if !still_tracked {
            let (repo, number) = (&row.issue.repo, row.issue.number);
            release_hold(host.as_ref(), &owner_session, "issue", repo, number).await;
        }
    }
    Ok(IssueTrackRes {
        issue: issue_for(principal.is_session(), &row, &state.viewer()),
        session_id: owner_session,
    })
}

async fn fetch_issue_for_track(
    state: &PluginState,
    host: &Arc<dyn Host>,
    repo: &str,
    number: i64,
) -> Result<(String, dyna_github_core::FeedItem), HostError> {
    let (transport, client) = state.client(Arc::clone(host));
    let pair = client.issue(repo, number).await.map_err(|err| {
        if err.is_not_found() {
            HostError::new(
                "not_found",
                "GitHub has no such issue; a pull request is tracked with pr track",
            )
        } else {
            HostError::new("unavailable", format!("GitHub did not answer: {err}"))
        }
    })?;
    state.sync_token_from(&transport);
    Ok(pair)
}

async fn ensure_issue_repo_in_room(
    host: &dyn Host,
    room_id: &str,
    repo: &str,
) -> Result<(), HostError> {
    let repos = load_repos(host).await?;
    if !repos.values().any(|r| r.room_id == room_id && r.repo == repo) {
        return Err(HostError::new(
            "forbidden",
            format!("repository {repo} is not in this room; the owner can track it"),
        ));
    }
    Ok(())
}

async fn insert_tracked_issue<H: Host + ?Sized>(
    host: &H,
    row: TrackedIssue,
) -> Result<(), HostError> {
    let key = item_key(&row.issue.repo, row.issue.number);
    modify(host, KEY_ISSUES, |issues: &mut BTreeMap<String, TrackedIssue>| {
        if let Some(existing) = issues.get(&key) {
            return Err(HostError::new(
                "conflict",
                format!("session {} already tracks this issue", existing.session_id),
            ));
        }
        issues.insert(key.clone(), row);
        Ok(())
    })
    .await
}

pub(crate) async fn issue_untrack(
    host: &dyn Host,
    principal: &Principal,
    req: IssueUntrackReq,
) -> Result<(), HostError> {
    validate_repo_and_number(&req.repo, req.number)?;
    let key = item_key(&req.repo, req.number);
    let existing = modify(host, KEY_ISSUES, |issues: &mut BTreeMap<String, TrackedIssue>| {
        let Some(existing) = issues.get(&key) else {
            return Err(HostError::new("not_found", "issue is not tracked"));
        };
        check_room_access(principal, &existing.room_id)?;
        check_untrack_authority(principal, &existing.session_id, &req.managed_sessions)?;
        Ok(issues.remove(&key))
    })
    .await?;
    if let Some(existing) = existing {
        release_hold(host, &existing.session_id, "issue", &req.repo, req.number).await;
    }
    Ok(())
}

pub(crate) async fn issue_status(
    state: &PluginState,
    host: &dyn Host,
    principal: &Principal,
    req: IssueStatusReq,
) -> Result<IssueStatusRes, HostError> {
    validate_repo_and_number(&req.repo, req.number)?;
    let issues = load_issues(host).await?;
    let Some(row) = issues.get(&item_key(&req.repo, req.number)) else {
        return Err(HostError::new("not_found", "issue is not tracked"));
    };
    check_room_access(principal, &row.room_id)?;
    Ok(IssueStatusRes {
        issue: issue_for(principal.is_session(), row, &state.viewer()),
        session_id: row.session_id.clone(),
    })
}

pub(crate) async fn issue_list(
    state: &PluginState,
    host: &dyn Host,
    principal: &Principal,
    req: IssueListReq,
) -> Result<IssueListRes, HostError> {
    let target_room = resolve_list_room(principal, &req.room_id)?;
    let issues = load_issues(host).await?;
    let viewer = state.viewer();
    let list = issues
        .values()
        .filter(|row| target_room.is_empty() || row.room_id == target_room)
        .filter(|row| req.session_id.is_empty() || row.session_id == req.session_id)
        .filter(|row| req.all || row.issue.state == IssueState::Open)
        .map(|row| issue_for(principal.is_session(), row, &viewer))
        .collect();
    Ok(IssueListRes { issues: list })
}

pub(crate) async fn register_repo(
    host: &dyn Host,
    req: RegisterRepoReq,
) -> Result<(), HostError> {
    if !valid_repo(&req.repo) {
        return Err(HostError::new("invalid", "repo must be owner/name"));
    }
    if req.room_id.trim().is_empty() {
        return Err(HostError::new("invalid", "room_id is required"));
    }
    let reg_id = format!("reg_{}", host.now_ms());
    {
        let _hold = host.gate().hold().await;
        let mut repos = load_repos(host).await?;
        let existing_key = repos
            .iter()
            .find(|(_, r)| r.repo.eq_ignore_ascii_case(&req.repo))
            .map(|(k, _)| k.clone());
        let target_key = if let Some(key) = existing_key {
            let Some(existing) = repos.get(&key).cloned() else {
                return Ok(());
            };
            if existing.room_id != req.room_id {
                return Err(HostError::new(
                    "conflict",
                    format!(
                        "repository {} is already registered to room {}",
                        existing.repo, existing.room_id
                    ),
                ));
            }
            let Some(pr_events) = req.pr_events else {
                return Ok(());
            };
            if existing.pr_events == pr_events {
                return Ok(());
            }
            repos.insert(
                key.clone(),
                RegisteredRepo {
                    pr_events,
                    ..existing
                },
            );
            key
        } else {
            let pr_events = req.pr_events.unwrap_or(false);
            repos.insert(
                req.repo.clone(),
                RegisteredRepo {
                    repo: req.repo.clone(),
                    room_id: req.room_id.clone(),
                    registration: reg_id,
                    pr_events,
                },
            );
            req.repo.clone()
        };
        put_kv(host, KEY_REPOS, &repos).await?;
        let mut watches = load_room_watches(host).await?;
        if sync_repo_watches(&mut watches, &target_key, repos.get(&target_key)) {
            put_kv(host, KEY_ROOM_WATCHES, &watches).await?;
        }
    }
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({ "kind": "github_repos", "room_id": req.room_id }),
        )
        .await;
    Ok(())
}

pub(crate) async fn set_repo_pr_events(
    host: &dyn Host,
    req: SetRepoPrEventsReq,
) -> Result<(), HostError> {
    if !valid_repo(&req.repo) {
        return Err(HostError::new("invalid", "repo must be owner/name"));
    }
    let room_id = {
        let _hold = host.gate().hold().await;
        let mut repos = load_repos(host).await?;
        let existing_key = repos
            .iter()
            .find(|(_, r)| r.repo.eq_ignore_ascii_case(&req.repo))
            .map(|(k, _)| k.clone());
        let Some(key) = existing_key else {
            return Err(HostError::new("not_found", "repository is not registered"));
        };
        let Some(existing) = repos.get(&key).cloned() else {
            return Err(HostError::new("not_found", "repository is not registered"));
        };
        if !req.room_id.is_empty() && existing.room_id != req.room_id {
            return Err(HostError::new(
                "conflict",
                format!(
                    "repository {} is already registered to room {}",
                    existing.repo, existing.room_id
                ),
            ));
        }
        if existing.pr_events == req.pr_events {
            return Ok(());
        }
        let room_id = existing.room_id.clone();
        repos.insert(
            key.clone(),
            RegisteredRepo {
                pr_events: req.pr_events,
                ..existing
            },
        );
        put_kv(host, KEY_REPOS, &repos).await?;
        let mut watches = load_room_watches(host).await?;
        if sync_repo_watches(&mut watches, &key, repos.get(&key)) {
            put_kv(host, KEY_ROOM_WATCHES, &watches).await?;
        }
        room_id
    };
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({ "kind": "github_repos", "room_id": room_id }),
        )
        .await;
    Ok(())
}

pub(crate) async fn list_repos(
    host: &dyn Host,
    principal: &Principal,
    req: ListReposReq,
) -> Result<ListReposRes, HostError> {
    let target_room = resolve_list_room(principal, &req.room_id)?;
    let repos = load_repos(host).await?;
    let list = repos
        .into_values()
        .filter(|r| target_room.is_empty() || r.room_id == target_room)
        .map(|r| RoomRepoInfo {
            repo: r.repo,
            room_id: r.room_id,
            pr_events: r.pr_events,
        })
        .collect();
    Ok(ListReposRes { repos: list })
}

fn sync_repo_watches(
    watches: &mut BTreeMap<String, Vec<RoomPrWatch>>,
    repo: &str,
    reg: Option<&RegisteredRepo>,
) -> bool {
    let Some(reg) = reg.filter(|r| r.pr_events) else {
        return watches.remove(repo).is_some();
    };
    let list = watches.entry(repo.to_owned()).or_default();
    let before = list.len();
    list.retain(|w| w.room == reg.room_id);
    let mut changed = list.len() != before;
    if list.is_empty() {
        list.push(RoomPrWatch {
            room: reg.room_id.clone(),
            repo: repo.to_owned(),
            census_at: 0,
            rows: BTreeMap::new(),
        });
        changed = true;
    }
    changed
}

pub(crate) async fn unregister_repo(
    host: &dyn Host,
    req: UnregisterRepoReq,
) -> Result<(), HostError> {
    let removed_room = {
        let _hold = host.gate().hold().await;
        let mut repos = load_repos(host).await?;
        let key = repos
            .iter()
            .find(|(_, r)| r.repo.eq_ignore_ascii_case(&req.repo))
            .filter(|(_, r)| req.room_id.is_empty() || r.room_id == req.room_id)
            .map(|(k, _)| k.clone());
        let Some(key) = key else {
            return Ok(());
        };
        let removed_room = repos.remove(&key).map(|r| r.room_id);
        put_kv(host, KEY_REPOS, &repos).await?;
        let mut watches = load_room_watches(host).await?;
        if sync_repo_watches(&mut watches, &key, None) {
            put_kv(host, KEY_ROOM_WATCHES, &watches).await?;
        }
        removed_room
    };
    let room_id = if !req.room_id.is_empty() {
        req.room_id
    } else {
        removed_room.unwrap_or_default()
    };
    let _ = host
        .emit(
            topics::UI_UPDATED,
            json!({ "kind": "github_repos", "room_id": room_id }),
        )
        .await;
    Ok(())
}

pub(crate) async fn reconcile_room_watches(host: &dyn Host) {
    let _hold = host.gate().hold().await;
    let (Ok(repos), Ok(mut watches)) = (load_repos(host).await, load_room_watches(host).await)
    else {
        host.log("warn", "could not read repos or room watches to reconcile them");
        return;
    };
    let mut changed = false;
    let names: BTreeSet<String> = repos.keys().chain(watches.keys()).cloned().collect();
    for repo in &names {
        changed |= sync_repo_watches(&mut watches, repo, repos.get(repo));
    }
    if changed && let Err(err) = put_kv(host, KEY_ROOM_WATCHES, &watches).await {
        host.log("warn", &format!("could not write reconciled room watches: {}", err.message));
    }
}

pub(crate) async fn poll(state: &PluginState, host: Arc<dyn Host>) -> Result<(), HostError> {
    let poll_store = Arc::new(PluginPollStore::new(Arc::clone(&host)));
    let (transport, client) = state.client(Arc::clone(&host));
    let poller = Poller::with_state(
        SharedPollStore(Arc::clone(&poll_store)),
        client,
        state.poller_state.clone(),
    );
    let res = poller.pass().await;
    state.sync_token_from(&transport);
    for (repo, status) in poll_store.take_status_updates() {
        let _ = save_poll_status(host.as_ref(), &repo, &status).await;
    }
    flush_effects(host.as_ref(), poll_store.take_effects()).await;
    res.map_err(|err| HostError::new("poll_failed", err.to_string()))
}

pub(crate) async fn poll_status(host: &dyn Host) -> Result<PollStatusRes, HostError> {
    let statuses = load_poll_status(host).await?;
    Ok(PollStatusRes { statuses })
}
