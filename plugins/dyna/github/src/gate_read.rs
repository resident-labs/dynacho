use std::sync::Arc;

use dyna_github_core::{GitHubClient, format_rfc3339_ms};
use dyna_session_contracts::{GetNodeReq, METHOD_GET_NODE, SESSION_TREE, SessionTreeNode};
use serde_json::{Value, json};

use crate::gate::{Reply, Request, room_repos, submit};
use crate::host::{Host, HostError, call_json};
use crate::ops::PluginState;
use crate::ops_api::{fetch, shape};
use crate::rest::{Normalised, classify};
use crate::transport::{ApiResponse, NachoGitHubTransport};

pub(crate) fn quota_guard(client: &GitHubClient<NachoGitHubTransport>) -> Result<(), HostError> {
    let (reset_ms, low) = client.low();
    if low {
        return Err(HostError::new(
            "github_quota",
            format!(
                "GitHub quota is low; try again after {}",
                format_rfc3339_ms(reset_ms)
            ),
        ));
    }
    Ok(())
}

pub(crate) async fn read(
    state: &PluginState,
    host: Arc<dyn Host>,
    ids: (&str, &str),
    norm: &Normalised,
) -> Result<Value, HostError> {
    quota_guard(&state.client(Arc::clone(&host)).1)?;
    let Some(repo) = norm.repo() else {
        return read_other(host.as_ref(), ids, norm).await;
    };
    if matches!(norm.segments().as_slice(), ["repos", _, _, "actions", "jobs", id, "logs"] if id.bytes().all(|b| b.is_ascii_digit()))
    {
        let mut request = norm.clone();
        let window = LogWindow::take(&mut request)?;
        let response = read_repo_raw(state, host, ids.1, &repo, &request).await?;
        return crate::ops_api::shape_log(&response, window);
    }
    let response = read_repo_raw(state, host, ids.1, &repo, norm).await?;
    shape(&response)
}

pub(crate) enum LogWindow {
    Offset(usize),
    Tail,
}

impl LogWindow {
    fn take(request: &mut Normalised) -> Result<Self, HostError> {
        let offset = request.query.remove("offset");
        match request.query.remove("tail").as_deref() {
            Some("true") if offset.is_none() => Ok(Self::Tail),
            Some("true") => Err(HostError::new(
                "invalid",
                "use either offset or tail, not both",
            )),
            None | Some("false") => offset.map_or(Ok(Self::Offset(0)), |raw| {
                raw.parse::<usize>().map(Self::Offset).map_err(|_| {
                    HostError::new("invalid", "log offset must be a nonnegative byte offset")
                })
            }),
            _ => Err(HostError::new("invalid", "log tail must be true or false")),
        }
    }
}

pub(crate) async fn read_raw(
    state: &PluginState,
    host: Arc<dyn Host>,
    room_id: &str,
    norm: &Normalised,
) -> Result<ApiResponse, HostError> {
    quota_guard(&state.client(Arc::clone(&host)).1)?;
    let Some(repo) = norm.repo() else {
        return Err(HostError::new("invalid", "path must name a repository"));
    };
    read_repo_raw(state, host, room_id, &repo, norm).await
}

async fn read_repo_raw(
    state: &PluginState,
    host: Arc<dyn Host>,
    room_id: &str,
    repo: &str,
    norm: &Normalised,
) -> Result<ApiResponse, HostError> {
    if !room_repos(host.as_ref(), room_id)
        .await?
        .iter()
        .any(|r| r == repo)
    {
        require_public(state, &host, repo).await?;
    }
    fetch(state, host, norm).await
}

async fn require_public(
    state: &PluginState,
    host: &Arc<dyn Host>,
    repo: &str,
) -> Result<(), HostError> {
    let transport = state.transport(Arc::clone(host));
    let response = transport
        .request("GET", &format!("/repos/{repo}"), None)
        .await?;
    state.sync_token_from(&transport);
    let parsed: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
    if response.status == 200 && parsed["private"] == json!(false) {
        return Ok(());
    }
    Err(HostError::new(
        "forbidden",
        format!("{repo} is not public and not in your room, so it cannot be read"),
    ))
}

async fn read_other(
    host: &dyn Host,
    ids: (&str, &str),
    norm: &Normalised,
) -> Result<Value, HostError> {
    let node: SessionTreeNode = call_json(
        host,
        SESSION_TREE,
        METHOD_GET_NODE,
        &GetNodeReq {
            session_id: ids.0.to_owned(),
        },
    )
    .await?;
    if node.parent_id.is_some() || node.scope_id != ids.1 {
        return Err(HostError::new(
            "forbidden",
            "only the room's root session may read outside the room's repositories (search, user, gists, notifications, graphql)",
        ));
    }
    let class = classify(norm, "");
    let request = Request {
        ids,
        norm,
        group: class.group,
        kind: class.kind(true),
        reply: Reply::Rest,
    };
    submit(host, &request).await
}
