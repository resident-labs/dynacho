use std::sync::Arc;

use dyna_github_core::valid_repo;
use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SESSION_TREE, SessionTreeNode};
use nacho_contracts::runtime::ListRuntimesRes;
use nacho_contracts::services;
use nacho_contracts::tools::{InvokeToolReq, InvokeToolRes};
use serde::Deserialize;
use serde_json::{Value, json};

const METHOD_SANDBOX_INVOKE_TOOL: &str = "sandbox_invoke_tool";

#[derive(Deserialize)]
struct ThreadSandboxRes {
    #[serde(default)]
    runtime_id: Option<String>,
}

async fn bound_service(host: &dyn Host, session_id: &str) -> Result<Option<String>, HostError> {
    let binding: ThreadSandboxRes = call_json(
        host,
        services::RUNTIMES,
        "get_thread_sandbox",
        &json!({ "session_id": session_id }),
    )
    .await?;
    let Some(runtime_id) = binding
        .runtime_id
        .filter(|id| !id.is_empty() && id != "local")
    else {
        return Ok(None);
    };
    let listed: ListRuntimesRes = call_json(host, services::RUNTIMES, "list", &Value::Null).await?;
    Ok(listed
        .runtimes
        .into_iter()
        .find(|rt| rt.id == runtime_id)
        .map(|rt| rt.service))
}

use crate::git_auth::mint_token;
use crate::host::{Host, HostError, call_json, decode};
use crate::ops::{GitIdentity, PluginState};
use crate::store::load_repos;
use crate::transport::redact_token;

#[derive(Debug, Clone, Deserialize)]
struct WorkspacePreparePayload {
    session_id: String,
    room_id: String,
    #[serde(default)]
    session_name: String,
}

pub(crate) async fn on_workspace_prepare(
    state: &PluginState,
    host: Arc<dyn Host>,
    input: Value,
) -> Result<Value, HostError> {
    let req: WorkspacePreparePayload = decode(input.clone())?;
    if req.session_id.trim().is_empty() || req.room_id.trim().is_empty() {
        return Ok(input);
    }
    let repos = room_repos(host.as_ref(), &req.room_id).await?;
    if repos.is_empty() {
        return Ok(input);
    }
    let Ok(Some(sandbox_service)) = bound_service(host.as_ref(), &req.session_id).await else {
        return Ok(input);
    };
    let git_base = state.git_base_url().ok_or_else(|| {
        HostError::new(
            "git_proxy_unconfigured",
            "git_base_url is not configured on host",
        )
    })?;
    let branch = req.session_name.trim();
    if branch.is_empty() {
        return Err(HostError::new(
            "workspace_prepare_failed",
            "session_name is required to check out branch",
        ));
    }
    let identity = resolve_git_identity(state, Arc::clone(&host)).await?;
    let token = mint_token(host.as_ref(), &req.session_id, &req.room_id).await?;
    let cmd = build_prepare_script(&git_base, &token, branch, &identity, &repos)?;
    run_prepare_script(host.as_ref(), &sandbox_service, &req.session_id, &cmd, &token).await?;
    Ok(input)
}

async fn run_prepare_script(
    host: &dyn Host,
    sandbox_service: &str,
    session_id: &str,
    cmd: &str,
    token: &str,
) -> Result<(), HostError> {
    let invoke = InvokeToolReq {
        session_id: session_id.to_owned(),
        tool_name: "run_command".to_owned(),
        arguments: json!({ "command": cmd, "cwd": "/" }),
        parent_call_id: None,
    };
    let res: InvokeToolRes = call_json(
        host,
        sandbox_service,
        METHOD_SANDBOX_INVOKE_TOOL,
        &invoke,
    )
    .await
    .map_err(|err| {
        HostError::new(
            "workspace_prepare_failed",
            redact_token(&err.message, token),
        )
    })?;
    if !res.ok {
        let detail = redact_token(&res.output, token);
        return Err(HostError::new(
            "workspace_prepare_failed",
            format!(
                "git workspace prepare failed ({}): {}",
                res.summary,
                detail.trim()
            ),
        ));
    }
    Ok(())
}

pub(crate) async fn on_system_prompt(host: &dyn Host, mut input: Value) -> Result<Value, HostError> {
    let Some(session_id) = input
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(input);
    };
    let req = GetNodeReq {
        session_id: session_id.to_owned(),
    };
    let Ok(node) = call_json::<_, _, SessionTreeNode>(host, SESSION_TREE, METHOD_GET_NODE, &req).await
    else {
        return Ok(input);
    };
    let Ok(repos) = room_repos(host, &node.scope_id).await else {
        return Ok(input);
    };
    if repos.is_empty() {
        return Ok(input);
    }
    let Ok(Some(_)) = bound_service(host, session_id).await else {
        return Ok(input);
    };
    let paths: Vec<String> = repos.iter().map(|r| format!("/workspace/{r}")).collect();
    let content = format!(
        "Room repositories (checked out under /workspace/<owner>/<repo>): {}",
        paths.join(", ")
    );
    if let Some(sections) = input.get_mut("sections").and_then(Value::as_array_mut) {
        sections.push(json!({
            "id": "dyna.github.repos",
            "title": "Room repositories",
            "content": content,
        }));
    }
    Ok(input)
}

async fn resolve_git_identity(
    state: &PluginState,
    host: Arc<dyn Host>,
) -> Result<GitIdentity, HostError> {
    if let Some(cached) = state.cached_git_identity() {
        return Ok(cached);
    }
    let transport = state.transport(host);
    let resp = transport.request("GET", "/user", None).await?;
    state.sync_token_from(&transport);
    if resp.status >= 400 {
        return Err(HostError::new(
            "workspace_prepare_failed",
            format!("could not read GitHub user identity: HTTP {}", resp.status),
        ));
    }
    let parsed: Value = serde_json::from_str(&resp.body)
        .map_err(|err| HostError::new("github_decode", err.to_string()))?;
    let login = parsed
        .get("login")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            HostError::new("workspace_prepare_failed", "GitHub /user response missing login")
        })?;
    let name = parsed
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(login)
        .to_owned();
    let email = match parsed.get("id").and_then(Value::as_u64) {
        Some(id) => format!("{id}+{login}@users.noreply.github.com"),
        None => format!("{login}@users.noreply.github.com"),
    };
    let identity = GitIdentity { name, email };
    state.set_cached_git_identity(identity.clone());
    Ok(identity)
}

async fn room_repos(host: &dyn Host, room_id: &str) -> Result<Vec<String>, HostError> {
    let repos = load_repos(host).await?;
    Ok(repos
        .into_values()
        .filter(|r| r.room_id == room_id && valid_repo(&r.repo))
        .map(|r| r.repo)
        .collect())
}

fn build_prepare_script(
    git_base_url: &str,
    token: &str,
    branch: &str,
    identity: &GitIdentity,
    repos: &[String],
) -> Result<String, HostError> {
    let (scheme, authority) = split_base_url(git_base_url)?;
    let cred_line = format!("{scheme}://x-session:{token}@{authority}");
    let mut lines = vec![
        "set -eu".to_owned(),
        "mkdir -p /workspace".to_owned(),
        format!(
            "(umask 077 && printf '%s\\n' {} > \"$HOME/.git-credentials\" && chmod 600 \"$HOME/.git-credentials\")",
            shell_quote(&cred_line)
        ),
        "git config --global credential.helper store".to_owned(),
        format!(
            "git config --global user.name {}",
            shell_quote(&identity.name)
        ),
        format!(
            "git config --global user.email {}",
            shell_quote(&identity.email)
        ),
    ];
    for repo in repos {
        let Some((owner, _)) = repo.split_once('/') else {
            continue;
        };
        let remote_url = format!("{scheme}://x-session@{authority}/git/{repo}.git");
        let dir = format!("/workspace/{repo}");
        let owner_dir = format!("/workspace/{owner}");
        let q_owner = shell_quote(&owner_dir);
        let q_dir = shell_quote(&dir);
        let q_url = shell_quote(&remote_url);
        let q_branch = shell_quote(branch);
        lines.push(format!("mkdir -p {q_owner}"));
        lines.push(format!(
            "git config --global --fixed-value --replace-all safe.directory {q_dir} {q_dir}"
        ));
        lines.push(format!(
            "if [ ! -d {q_dir}/.git ]; then git clone --origin origin {q_url} {q_dir} && if git -C {q_dir} show-ref --verify --quiet \"refs/remotes/origin/\"{q_branch}; then git -C {q_dir} checkout -B {q_branch} \"origin/\"{q_branch}; else git -C {q_dir} checkout -B {q_branch}; fi; else git -C {q_dir} remote set-url origin {q_url}; fi"
        ));
    }
    Ok(lines.join(" && "))
}

fn split_base_url(raw: &str) -> Result<(&str, &str), HostError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(HostError::new(
            "git_proxy_unconfigured",
            format!("invalid git_base_url '{raw}'"),
        ));
    };
    let authority = rest.split('/').next().unwrap_or("").trim();
    if !matches!(scheme, "http" | "https") || authority.is_empty() {
        return Err(HostError::new(
            "git_proxy_unconfigured",
            format!("invalid git_base_url '{raw}'"),
        ));
    }
    Ok((scheme, authority))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
