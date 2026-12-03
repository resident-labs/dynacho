use std::sync::Arc;

use dyna_github_core::git_http::{
    PushPolicyInput, check_push_refs, constant_time_eq, sha256_hex,
};
use dyna_github_core::{PrState, valid_repo};
use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SESSION_TREE, SessionTreeNode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::host::{Host, HostError, call_json};
use crate::manifest::{GIT_TOKEN_PREFIX, git_token_key};
use crate::open_gate::room_sessions;
use crate::ops::PluginState;
use crate::store::{delete_kv, get_kv, list_kv, load_prs, load_repos, put_kv};
use crate::transport::fetch_github_token;

const DEFAULT_UPSTREAM: &str = "https://github.com";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredGitToken {
    pub session_id: String,
    pub room_id: String,
    pub token_hash: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AuthorizeGitHttpReq {
    pub token: String,
    pub repo: String,
    pub op: String,
    #[serde(default)]
    pub refs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AuthorizeGitHttpRes {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
}

pub(crate) async fn mint_token(
    host: &dyn Host,
    session_id: &str,
    room_id: &str,
) -> Result<String, HostError> {
    let key = git_token_key(session_id);
    let secret = generate_secret()?;
    let raw = format!("{session_id}.{secret}");
    let rec = StoredGitToken {
        session_id: session_id.to_owned(),
        room_id: room_id.to_owned(),
        token_hash: sha256_hex(raw.as_bytes()),
    };
    let _hold = host.gate().hold().await;
    put_kv(host, &key, &rec).await?;
    Ok(raw)
}

pub(crate) async fn revoke_session_tokens(host: &dyn Host, session_ids: &[String]) {
    let _hold = host.gate().hold().await;
    for sid in session_ids {
        let _ = delete_kv(host, &git_token_key(sid)).await;
    }
}

pub(crate) async fn revoke_room_tokens(host: &dyn Host, room_id: &str) {
    let _hold = host.gate().hold().await;
    let Ok(entries) = list_kv::<_, StoredGitToken>(host, GIT_TOKEN_PREFIX).await else {
        return;
    };
    for (key, rec) in entries {
        if rec.room_id == room_id {
            let _ = delete_kv(host, &key).await;
        }
    }
}

pub(crate) async fn authorize_git_http(
    state: &PluginState,
    host: Arc<dyn Host>,
    req: AuthorizeGitHttpReq,
) -> Result<AuthorizeGitHttpRes, HostError> {
    if req.token.trim().is_empty() {
        return Ok(reject("unauthorized", "missing session git token"));
    }
    if !valid_repo(&req.repo) {
        return Ok(reject("forbidden", "invalid repository name"));
    }
    let Some(tok_rec) = find_token(host.as_ref(), &req.token).await? else {
        return Ok(reject("unauthorized", "invalid session git token"));
    };
    let node = match fetch_open_session(host.as_ref(), &tok_rec.session_id).await {
        SessionLookup::Open(node) => node,
        SessionLookup::Closed => {
            revoke_session_tokens(host.as_ref(), &[tok_rec.session_id]).await;
            return Ok(reject("unauthorized", "session is closed"));
        }
        SessionLookup::Unavailable => {
            return Ok(reject("unavailable", "session lookup failed"));
        }
    };
    let repos = load_repos(host.as_ref()).await?;
    let Some(registered) = repos
        .values()
        .find(|r| r.room_id == tok_rec.room_id && r.repo.eq_ignore_ascii_case(&req.repo))
    else {
        return Ok(reject("forbidden", "repository not in room"));
    };
    if req.op == "push" {
        if let Some(reason) = check_push_allowed(
            state,
            Arc::clone(&host),
            (&tok_rec, &node),
            (&registered.repo, &req.refs),
        )
        .await?
        {
            return Ok(reject("deny_push", &reason));
        }
    } else if req.op != "read" {
        return Ok(reject("forbidden", "unsupported git operation"));
    }
    let github_token = fetch_github_token(host.as_ref()).await?;
    Ok(AuthorizeGitHttpRes {
        status: "allow".to_owned(),
        reason: None,
        github_token: Some(github_token),
        upstream: Some(DEFAULT_UPSTREAM.to_owned()),
    })
}

async fn check_push_allowed(
    state: &PluginState,
    host: Arc<dyn Host>,
    actor: (&StoredGitToken, &SessionTreeNode),
    target: (&str, &[String]),
) -> Result<Option<String>, HostError> {
    let (tok_rec, node) = actor;
    let (repo, refs) = target;
    if refs.is_empty() {
        return Ok(None);
    }
    let session_name = node
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&tok_rec.session_id);
    let sessions = room_sessions(host.as_ref(), &tok_rec.room_id).await?;
    let others: Vec<(&str, &str)> = sessions
        .iter()
        .map(|s| (s.id.as_str(), s.name.as_str()))
        .collect();
    let prs = load_prs(host.as_ref()).await?;
    let owned_pr_branches: Vec<&str> = prs
        .values()
        .filter(|row| {
            let push_repo = if row.head_repo.is_empty() {
                row.pr.repo.as_str()
            } else {
                row.head_repo.as_str()
            };
            row.session_id == tok_rec.session_id
                && row.pr.state == PrState::Open
                && push_repo.eq_ignore_ascii_case(repo)
                && !row.head_branch.is_empty()
        })
        .map(|row| row.head_branch.as_str())
        .collect();
    let default_branch = resolve_default_branch(state, host, repo).await?;
    let policy = PushPolicyInput {
        session_id: &tok_rec.session_id,
        session_name,
        other_sessions: &others,
        owned_pr_branches: &owned_pr_branches,
        default_branch: default_branch.as_deref(),
    };
    Ok(check_push_refs(refs, &policy).err())
}

async fn resolve_default_branch(
    state: &PluginState,
    host: Arc<dyn Host>,
    repo: &str,
) -> Result<Option<String>, HostError> {
    if let Some(cached) = state.cached_default_branch(repo) {
        return Ok(Some(cached));
    }
    let transport = state.transport(host);
    let resp = transport
        .request("GET", &format!("/repos/{repo}"), None)
        .await?;
    state.sync_token_from(&transport);
    if resp.status >= 400 {
        return Err(HostError::new(
            "github_failed",
            format!("could not read default branch for {repo}: HTTP {}", resp.status),
        ));
    }
    let parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|err| HostError::new("github_decode", err.to_string()))?;
    let branch = parsed
        .get("default_branch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref b) = branch {
        state.set_cached_default_branch(repo, b.clone());
    }
    Ok(branch)
}

async fn find_token(host: &dyn Host, raw: &str) -> Result<Option<StoredGitToken>, HostError> {
    let Some((session_id, secret)) = raw.rsplit_once('.') else {
        return Ok(None);
    };
    if session_id.is_empty() || secret.is_empty() {
        return Ok(None);
    }
    let Some(rec) = get_kv::<_, StoredGitToken>(host, &git_token_key(session_id)).await? else {
        return Ok(None);
    };
    let want = sha256_hex(raw.as_bytes());
    if constant_time_eq(rec.token_hash.as_bytes(), want.as_bytes()) {
        Ok(Some(rec))
    } else {
        Ok(None)
    }
}

enum SessionLookup {
    Open(SessionTreeNode),
    Closed,
    Unavailable,
}

async fn fetch_open_session(host: &dyn Host, session_id: &str) -> SessionLookup {
    let req = GetNodeReq {
        session_id: session_id.to_owned(),
    };
    match call_json::<_, _, SessionTreeNode>(host, SESSION_TREE, METHOD_GET_NODE, &req).await {
        Ok(node) if node.active => SessionLookup::Open(node),
        Ok(_) => SessionLookup::Closed,
        Err(_) => SessionLookup::Unavailable,
    }
}

fn generate_secret() -> Result<String, HostError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| HostError::new("rng_failed", err.to_string()))?;
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

fn reject(status: &str, reason: &str) -> AuthorizeGitHttpRes {
    AuthorizeGitHttpRes {
        status: status.to_owned(),
        reason: Some(reason.to_owned()),
        github_token: None,
        upstream: None,
    }
}
