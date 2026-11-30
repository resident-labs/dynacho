use std::sync::Arc;

use dyna_github_core::{PrState, PrSummary, TrackedPr, valid_repo};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::host::{Host, HostError};
use crate::integrations::hold_pr;
use crate::manifest::{KEY_PRS, item_key};
use crate::ops::{PluginState, Principal};
use crate::store::{
    BranchGrant, MAX_CAS_ATTEMPTS, cas_batch, cas_exhausted, load_branches, load_prs, load_repos,
    put_op,
};
use crate::transport::redact_token;

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct PrOpenReq {
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub base: String,
    #[serde(default)]
    pub head: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub subtree_sessions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PrOpenRes {
    pub number: i64,
    pub url: String,
    pub output: String,
    pub title: String,
    pub base: String,
    pub head: String,
    pub draft: bool,
}

#[derive(Deserialize)]
struct GitHubErrorItem {
    #[serde(default)]
    message: String,
}

#[derive(Default, Deserialize)]
struct GitHubCreatePrPayload {
    #[serde(default)]
    number: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    errors: Vec<GitHubErrorItem>,
}

pub(crate) async fn pr_open(
    state: &PluginState,
    host: Arc<dyn Host>,
    principal: &Principal,
    req: PrOpenReq,
) -> Result<PrOpenRes, HostError> {
    let (session_id, room_id) = resolve_open_actor(principal, &req)?;
    validate_open_fields(&req)?;
    let (repos, _) = load_repos(host.as_ref()).await?;
    if !repos.values().any(|r| r.room_id == room_id && r.repo == req.repo) {
        return Err(HostError::new("forbidden", format!("repository {} is not in the room", req.repo)));
    }
    let (head, defaulted) = resolve_and_check_head(host.as_ref(), &req, &session_id).await?;
    let transport = state.transport(Arc::clone(&host));
    let payload = json!({ "title": req.title, "body": req.body, "base": req.base, "head": head, "draft": req.draft });
    let (status, resp_text) = transport.post_json(&format!("/repos/{}/pulls", req.repo), &payload).await?;
    state.sync_token_from(&transport);
    let parsed: GitHubCreatePrPayload = serde_json::from_str(&resp_text).unwrap_or_default();
    if status != 201 {
        return Err(format_open_error(status, &parsed, &head, defaulted, &transport.current_token()));
    }
    if parsed.number <= 0 {
        return Err(HostError::new(
            "github_failed",
            "GitHub may have opened the PR but returned an invalid response; reconcile before retrying",
        ));
    }
    let url = format!("https://github.com/{}/pull/{}", req.repo, parsed.number);
    let output = record_opened_pr(
        host.as_ref(),
        OpenedPr {
            repo: &req.repo,
            number: parsed.number,
            session_id: &session_id,
            room_id: &room_id,
            head: &head,
            title: &req.title,
            draft: req.draft,
            url: &url,
        },
    )
    .await;
    Ok(PrOpenRes {
        number: parsed.number,
        url,
        output,
        title: req.title,
        base: req.base,
        head,
        draft: req.draft,
    })
}

fn resolve_open_actor(principal: &Principal, req: &PrOpenReq) -> Result<(String, String), HostError> {
    match principal {
        Principal::Session {
            session_id,
            room_id,
        } => Ok((session_id.clone(), room_id.clone())),
        Principal::Owner => {
            if req.session_id.is_empty() || req.room_id.is_empty() {
                return Err(HostError::new(
                    "invalid",
                    "session_id and room_id are required",
                ));
            }
            Ok((req.session_id.clone(), req.room_id.clone()))
        }
    }
}

fn validate_open_fields(req: &PrOpenReq) -> Result<(), HostError> {
    if !valid_repo(&req.repo) {
        return Err(HostError::new(
            "invalid",
            "the session has no repository; specify repo",
        ));
    }
    if req.title.trim().is_empty() {
        return Err(HostError::new("invalid", "title is required"));
    }
    if req.base.trim().is_empty() {
        return Err(HostError::new(
            "invalid",
            "base is required, such as main",
        ));
    }
    Ok(())
}

async fn resolve_and_check_head(
    host: &dyn Host,
    req: &PrOpenReq,
    session_id: &str,
) -> Result<(String, bool), HostError> {
    let (grants, _) = load_branches(host).await?;
    let own: Vec<&BranchGrant> = grants
        .iter()
        .filter(|g| g.session_id == session_id)
        .collect();
    let defaulted = req.head.is_empty();
    let head = if defaulted {
        own.first()
            .map(|g| g.branch.clone())
            .ok_or_else(|| {
                HostError::new(
                    "invalid",
                    "the session has no branch recorded yet; head was not given",
                )
            })?
    } else {
        req.head.clone()
    };
    let held_by_other = grants
        .iter()
        .any(|g| g.repo == req.repo && g.branch == head && g.session_id != session_id && !req.subtree_sessions.contains(&g.session_id));
    if held_by_other {
        return Err(HostError::new(
            "forbidden",
            format!("branch {head} is held by another session on {}", req.repo),
        ));
    }
    let allowed = grants.iter().any(|g| {
        let same_owner = g.session_id == session_id || req.subtree_sessions.contains(&g.session_id);
        same_owner && (g.branch == head || head.starts_with(&format!("{}-", g.branch)))
    });
    if !allowed {
        if own.is_empty() {
            return Err(HostError::new(
                "forbidden",
                format!(
                    "branch {head} is not recorded for this session or a session under it, and this session has no branch yet"
                ),
            ));
        }
        let names: Vec<&str> = own.iter().map(|g| g.branch.as_str()).collect();
        return Err(HostError::new(
            "forbidden",
            format!(
                "branch {head} is not owned by this session on {}; push to {}, or to a name that starts with {}-, and open the PR from that",
                req.repo,
                names.join(" or "),
                names[0]
            ),
        ));
    }
    Ok((head, defaulted))
}

fn format_open_error(
    status: u16,
    parsed: &GitHubCreatePrPayload,
    head: &str,
    defaulted: bool,
    token: &str,
) -> HostError {
    let mut parts = vec![format!("GitHub HTTP {status}"), parsed.message.clone()];
    for item in &parsed.errors {
        parts.push(item.message.clone());
    }
    if defaulted && status == 422 {
        parts.push(format!(
            "head was not given and defaulted to {head}; head names another branch"
        ));
    }
    HostError::new("github_failed", redact_token(&parts.join(": "), token))
}

struct OpenedPr<'a> {
    repo: &'a str,
    number: i64,
    session_id: &'a str,
    room_id: &'a str,
    head: &'a str,
    title: &'a str,
    draft: bool,
    url: &'a str,
}

async fn record_opened_pr(host: &dyn Host, opened: OpenedPr<'_>) -> String {
    let row = TrackedPr {
        pr: PrSummary {
            repo: opened.repo.to_owned(),
            number: opened.number,
            url: opened.url.to_owned(),
            title: opened.title.to_owned(),
            draft: opened.draft,
            state: PrState::Open,
            ..PrSummary::default()
        },
        session_id: opened.session_id.to_owned(),
        room_id: opened.room_id.to_owned(),
        head_repo: opened.repo.to_owned(),
        head_branch: opened.head.to_owned(),
        baseline: false,
        ..TrackedPr::default()
    };
    let res = save_opened_pr(host, row).await;
    match res {
        Ok(()) => {
            let _ = hold_pr(
                host,
                opened.session_id,
                opened.repo,
                opened.number,
                opened.url,
            )
            .await;
            opened.url.to_owned()
        }
        Err(err) => format!(
            "{}\nPR #{} is open, but recording its owner failed ({}); it is not tracked, and pr track adds it",
            opened.url, opened.number, err.message
        ),
    }
}

async fn save_opened_pr(host: &dyn Host, row: TrackedPr) -> Result<(), HostError> {
    let key = item_key(&row.pr.repo, row.pr.number);
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (mut prs, ver) = load_prs(host).await?;
        if prs.contains_key(&key) {
            return Err(HostError::new("conflict", "pull request is already tracked"));
        }
        prs.insert(key.clone(), row.clone());
        let op = put_op(KEY_PRS.to_owned(), &prs, Some(ver))?;
        if cas_batch(host, vec![op]).await? {
            return Ok(());
        }
    }
    Err(cas_exhausted("record_opened_pr"))
}
