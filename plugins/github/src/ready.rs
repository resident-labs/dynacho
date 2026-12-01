use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::gate::{check_scope, submit_edit};
use crate::gate_read::quota_guard;
use crate::host::{Host, HostError, encode};
use crate::ops::{PluginState, Principal};
use crate::ops_open::{ExecuteApprovedReq, check_requested_by};
use crate::rest::normalise;

pub(crate) const ACTIONS: [&str; 2] = ["ready", "draft"];

const READY_MUTATION: &str = "mutation($id: ID!) { markPullRequestReadyForReview(input: {pullRequestId: $id}) { pullRequest { number isDraft } } }";
const DRAFT_MUTATION: &str = "mutation($id: ID!) { convertPullRequestToDraft(input: {pullRequestId: $id}) { pullRequest { number isDraft } } }";

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct ReadyArgs {
    repo: String,
    number: i64,
    node_id: String,
    action: String,
}

fn mutation(args: &ReadyArgs) -> Result<Value, HostError> {
    let query = match args.action.as_str() {
        "ready" => READY_MUTATION,
        "draft" => DRAFT_MUTATION,
        other => {
            return Err(HostError::new(
                "forbidden",
                format!("'{other}' is not a pull request mutation this plugin sends"),
            ));
        }
    };
    Ok(json!({ "query": query, "variables": { "id": args.node_id } }))
}

async fn fetch_pr(
    state: &PluginState,
    host: &Arc<dyn Host>,
    path: &str,
) -> Result<(String, bool), HostError> {
    quota_guard(&state.client(Arc::clone(host)).1)?;
    let transport = state.transport(Arc::clone(host));
    let response = transport.request("GET", path, None).await?;
    state.sync_token_from(&transport);
    let pr: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
    match (
        response.status,
        pr["node_id"].as_str(),
        pr["draft"].as_bool(),
    ) {
        (200, Some(node_id), Some(draft)) => Ok((node_id.to_owned(), draft)),
        (status, _, _) => Err(HostError::new(
            "github_failed",
            format!("GitHub HTTP {status} reading {path}"),
        )),
    }
}

pub(crate) async fn run(
    state: &PluginState,
    host: Arc<dyn Host>,
    principal: &Principal,
    target: (&str, &str),
) -> Result<Value, HostError> {
    let (path, action) = target;
    let Principal::Session {
        session_id,
        room_id,
    } = principal
    else {
        return Err(HostError::new("forbidden", "pr ready is a session tool"));
    };
    let norm = normalise("GET", path, &Value::Null, &Value::Null)?;
    check_scope(host.as_ref(), room_id, &norm).await?;
    let (node_id, is_draft) = fetch_pr(state, &host, path).await?;
    if is_draft == (action == "draft") {
        return Ok(json!({ "unchanged": true }));
    }
    let number = norm
        .segments()
        .get(4)
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| HostError::new("invalid_input", "number must be a positive integer"))?;
    let args = ReadyArgs {
        repo: norm.repo().unwrap_or_default(),
        number,
        node_id,
        action: action.to_owned(),
    };
    let what = if action == "ready" {
        "mark ready for review"
    } else {
        "convert to draft"
    };
    let summary = format!("GitHub edit: {what} {}#{number}", args.repo);
    let card = json!({
        "title": summary,
        "body": format!("{what}: {}#{number}", args.repo),
        "details": { "repo": args.repo, "number": number, "action": action, "group": "edit" },
    });
    let ids = (session_id.as_str(), room_id.as_str());
    submit_edit(
        host.as_ref(),
        ids,
        (&norm, number),
        (summary, card, encode(&args)?),
    )
    .await
}

pub(crate) async fn execute(
    state: &PluginState,
    host: Arc<dyn Host>,
    approved: ExecuteApprovedReq,
    args: ReadyArgs,
) -> Result<Value, HostError> {
    check_requested_by(&approved)?;
    if approved.kind != "github.edit" && approved.kind != "github.edit.foreign" {
        return Err(HostError::new(
            "forbidden",
            format!("kind '{}' does not match the stored request", approved.kind),
        ));
    }
    let body = mutation(&args)?;
    let path = format!("/repos/{}/pulls/{}", args.repo, args.number);
    let norm = normalise("GET", &path, &Value::Null, &Value::Null)?;
    check_scope(host.as_ref(), &approved.room_id, &norm).await?;
    let (node_id, _) = fetch_pr(state, &host, &path).await?;
    if node_id != args.node_id {
        return Err(HostError::new(
            "forbidden",
            "the pull request no longer matches the stored request",
        ));
    }
    let transport = state.transport(host);
    let response = transport.request("POST", "/graphql", Some(&body)).await?;
    state.sync_token_from(&transport);
    let parsed: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
    if response.status >= 400 || !parsed["errors"].is_null() {
        return Err(HostError::new(
            "github_failed",
            format!("GitHub HTTP {}: {}", response.status, parsed["errors"]),
        ));
    }
    Ok(json!({ "status": response.status, "data": parsed["data"] }))
}
