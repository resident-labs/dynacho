use std::collections::BTreeMap;
use std::sync::Arc;

use dyna_github_core::{PrState, PrSummary, TrackedPr};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::host::{Host, HostError, decode};
use crate::integrations::hold_pr;
use crate::manifest::{ID, KEY_PRS, item_key};
use crate::open_gate::check_open;
use crate::ops::PluginState;
use crate::store::modify;
use crate::transport::redact_token;

pub(crate) const KIND_PR_OPEN: &str = "github.pr_open";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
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
    pub head_defaulted: bool,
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

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ExecuteApprovedReq {
    pub kind: String,
    pub room_id: String,
    pub requested_by: String,
    #[serde(default)]
    pub args: serde_json::Value,
}

pub(crate) fn check_requested_by(approved: &ExecuteApprovedReq) -> Result<(), HostError> {
    if approved.requested_by != ID {
        return Err(HostError::new(
            "forbidden",
            format!(
                "execute_approved requested_by '{}' is not '{ID}'",
                approved.requested_by
            ),
        ));
    }
    Ok(())
}

fn check_approved(approved: &ExecuteApprovedReq) -> Result<(), HostError> {
    check_requested_by(approved)?;
    if approved.kind != KIND_PR_OPEN {
        return Err(HostError::new(
            "unknown_kind",
            format!("unsupported approved kind '{}'", approved.kind),
        ));
    }
    Ok(())
}

pub(crate) async fn execute_open(
    state: &PluginState,
    host: Arc<dyn Host>,
    approved: ExecuteApprovedReq,
) -> Result<PrOpenRes, HostError> {
    check_approved(&approved)?;
    let mut req: PrOpenReq = decode(approved.args)?;
    let session_id = req.session_id.clone();
    let room_id = approved.room_id;
    let checked = check_open(host.as_ref(), &req, (&session_id, &room_id)).await?;
    req.repo = checked.repo;
    let head = checked.head;
    let defaulted = req.head_defaulted;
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
    modify(host, KEY_PRS, |prs: &mut BTreeMap<String, TrackedPr>| {
        if prs.contains_key(&key) {
            return Err(HostError::new("conflict", "pull request is already tracked"));
        }
        prs.insert(key.clone(), row);
        Ok(())
    })
    .await
}
