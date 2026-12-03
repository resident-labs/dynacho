use std::sync::Arc;

use dyna_github_core::valid_repo;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::gate::{GithubApiReq, github_api, room_repos};
use crate::gate_read;
use crate::host::{Host, HostError, decode};
use crate::ops::{PluginState, Principal};
use crate::ops_api;
use crate::ready;
use crate::rest::normalise;

#[derive(Debug, Default, Deserialize)]
struct TypedArgs {
    #[serde(default)]
    repo: String,
    number: Option<i64>,
    title: Option<String>,
    body: Option<String>,
    labels: Option<Vec<String>>,
    assignees: Option<Vec<String>>,
    event: Option<String>,
    method: Option<String>,
    commit_title: Option<String>,
    commit_message: Option<String>,
    reason: Option<String>,
    #[serde(default)]
    include_body: bool,
}

fn invalid(message: impl Into<String>) -> HostError {
    HostError::new("invalid_input", message)
}

fn fields(pairs: Vec<(&str, Option<Value>)>) -> Value {
    let mut map = Map::new();
    for (key, value) in pairs {
        if let Some(value) = value {
            map.insert(key.to_owned(), value);
        }
    }
    Value::Object(map)
}

fn some<T: serde::Serialize>(value: &Option<T>) -> Option<Value> {
    value.as_ref().map(|v| json!(v))
}

fn pick(value: &Option<String>, allowed: &[&str], name: &str) -> Result<Option<String>, HostError> {
    match value.as_deref() {
        None => Ok(None),
        Some(v) if allowed.contains(&v) => Ok(Some(v.to_owned())),
        Some(v) => Err(invalid(format!(
            "{name} '{v}' is not one of {}",
            allowed.join(", ")
        ))),
    }
}

impl TypedArgs {
    fn base(&self) -> Result<String, HostError> {
        if !valid_repo(&self.repo) {
            return Err(invalid("repo must be owner/name"));
        }
        Ok(format!("/repos/{}", self.repo))
    }

    fn item(&self, kind: &str) -> Result<String, HostError> {
        let number = self
            .number
            .filter(|n| *n > 0)
            .ok_or_else(|| invalid("number must be a positive integer"))?;
        Ok(format!("{}/{kind}/{number}", self.base()?))
    }

    fn edits(&self) -> Value {
        fields(vec![
            ("title", some(&self.title)),
            ("body", some(&self.body)),
            ("labels", some(&self.labels)),
            ("assignees", some(&self.assignees)),
        ])
    }
}

fn request(method: &str, path: String, body: Value) -> GithubApiReq {
    GithubApiReq::new(method, path, body)
}

fn comment(a: &TypedArgs) -> Result<Vec<GithubApiReq>, HostError> {
    let body = a.body.as_ref().filter(|b| !b.trim().is_empty());
    let body = body.ok_or_else(|| invalid("body is required"))?;
    let path = format!("{}/comments", a.item("issues")?);
    Ok(vec![request("POST", path, json!({ "body": body }))])
}

fn review(a: &TypedArgs) -> Result<Vec<GithubApiReq>, HostError> {
    let allowed = ["comment", "approve", "request_changes"];
    let event = pick(&a.event, &allowed, "event")?
        .ok_or_else(|| invalid("event is required: comment, approve or request_changes"))?
        .to_ascii_uppercase();
    if event != "APPROVE" && a.body.as_ref().is_none_or(|b| b.trim().is_empty()) {
        return Err(invalid("body is required for comment and request_changes"));
    }
    let body = fields(vec![("event", Some(json!(event))), ("body", some(&a.body))]);
    let path = format!("{}/reviews", a.item("pulls")?);
    Ok(vec![request("POST", path, body)])
}

fn merge(a: &TypedArgs) -> Result<Vec<GithubApiReq>, HostError> {
    let method = pick(&a.method, &["merge", "squash", "rebase"], "method")?;
    let body = fields(vec![
        ("merge_method", method.map(|m| json!(m))),
        ("commit_title", some(&a.commit_title)),
        ("commit_message", some(&a.commit_message)),
    ]);
    let path = format!("{}/merge", a.item("pulls")?);
    Ok(vec![request("PUT", path, body)])
}

fn pr_edit(a: &TypedArgs) -> Result<Vec<GithubApiReq>, HostError> {
    let mut sent = Vec::new();
    let pull = fields(vec![("title", some(&a.title)), ("body", some(&a.body))]);
    if pull.as_object().is_some_and(|m| !m.is_empty()) {
        sent.push(request("PATCH", a.item("pulls")?, pull));
    }
    let extra = fields(vec![
        ("labels", some(&a.labels)),
        ("assignees", some(&a.assignees)),
    ]);
    if extra.as_object().is_some_and(|m| !m.is_empty()) {
        sent.push(request("PATCH", a.item("issues")?, extra));
    }
    if sent.is_empty() {
        return Err(invalid("edit needs title, body, labels or assignees"));
    }
    Ok(sent)
}

fn issue_edit(a: &TypedArgs) -> Result<Vec<GithubApiReq>, HostError> {
    let body = a.edits();
    if body.as_object().is_some_and(|m| m.is_empty()) {
        return Err(invalid("edit needs title, body, labels or assignees"));
    }
    Ok(vec![request("PATCH", a.item("issues")?, body)])
}

fn issue_open(a: &TypedArgs) -> Result<Vec<GithubApiReq>, HostError> {
    if a.title.as_ref().is_none_or(|t| t.trim().is_empty()) {
        return Err(invalid("title is required"));
    }
    Ok(vec![request(
        "POST",
        format!("{}/issues", a.base()?),
        a.edits(),
    )])
}

fn set_state(a: &TypedArgs, kind: &str, state: &str) -> Result<Vec<GithubApiReq>, HostError> {
    let reason = match kind {
        "issues" => pick(&a.reason, &["completed", "not_planned"], "reason")?,
        _ => None,
    };
    let body = fields(vec![
        ("state", Some(json!(state))),
        ("state_reason", reason.map(|r| json!(r))),
    ]);
    Ok(vec![request("PATCH", a.item(kind)?, body)])
}

fn read(a: &TypedArgs, kind: &str) -> Result<Vec<GithubApiReq>, HostError> {
    Ok(vec![request("GET", a.item(kind)?, Value::Null)])
}

fn build(method: &str, a: &TypedArgs) -> Result<Vec<GithubApiReq>, HostError> {
    match method {
        "pr_comment" | "issue_comment" => comment(a),
        "pr_review" => review(a),
        "pr_edit" => pr_edit(a),
        "pr_merge" => merge(a),
        "pr_close" => set_state(a, "pulls", "closed"),
        "pr_reopen" => set_state(a, "pulls", "open"),
        "issue_open" => issue_open(a),
        "issue_read" => read(a, "issues"),
        "issue_edit" => issue_edit(a),
        "issue_close" => set_state(a, "issues", "closed"),
        "issue_reopen" => set_state(a, "issues", "open"),
        other => Err(HostError::new(
            "unknown_method",
            format!("unknown method '{other}'"),
        )),
    }
}

async fn with_room_repo(
    host: &dyn Host,
    principal: &Principal,
    args: &mut TypedArgs,
) -> Result<(), HostError> {
    if !args.repo.is_empty() {
        return Ok(());
    }
    let Principal::Session { room_id, .. } = principal else {
        return Err(invalid("repo is required"));
    };
    match room_repos(host, room_id).await?.as_slice() {
        [only] => {
            args.repo.clone_from(only);
            Ok(())
        }
        [] => Err(invalid("the room has no repository; specify repo")),
        _ => Err(invalid("the room has several repositories; specify repo")),
    }
}

async fn pr_read(
    state: &PluginState,
    host: Arc<dyn Host>,
    principal: &Principal,
    args: &TypedArgs,
) -> Result<Value, HostError> {
    let Principal::Session { room_id, .. } = principal else {
        return Err(HostError::new("forbidden", "github api is a session tool"));
    };
    let path = args.item("pulls")?;
    let norm = normalise("GET", &path, &Value::Null, &Value::Null)?;
    let response = gate_read::read_raw(state, host, room_id, &norm).await?;
    ops_api::shape_pr(&response, args.include_body)
}

pub(crate) async fn run(
    state: &PluginState,
    host: Arc<dyn Host>,
    principal: &Principal,
    call: (&str, Value),
) -> Result<Value, HostError> {
    let (method, input) = call;
    if !matches!(method.split_once('_'), Some(("pr" | "issue", _))) {
        return Err(HostError::new(
            "unknown_method",
            format!("unknown method '{method}'"),
        ));
    }
    let mut args: TypedArgs = decode(input)?;
    with_room_repo(host.as_ref(), principal, &mut args).await?;
    if method == "pr_read" {
        return pr_read(state, host, principal, &args).await;
    }
    if let Some(action) = method
        .strip_prefix("pr_")
        .filter(|a| ready::ACTIONS.contains(a))
    {
        let path = args.item("pulls")?;
        return ready::run(state, host, principal, (&path, action)).await;
    }
    let compact = |response: Value| {
        if method == "pr_edit"
            && let Some(number) = args.number
            && let Some(status @ 200..=299) = response["status"].as_u64()
        {
            let url = format!("https://github.com/{}/pull/{number}", args.repo);
            return json!({ "status": status, "number": number, "url": url });
        }
        response
    };
    let reqs = match <[GithubApiReq; 1]>::try_from(build(method, &args)?) {
        Ok([only]) => return github_api(state, host, principal, only).await.map(compact),
        Err(many) => many,
    };
    let mut results = Vec::new();
    for req in reqs {
        results.push(
            match github_api(state, Arc::clone(&host), principal, req).await {
                Ok(result) => json!({ "ok": true, "result": compact(result) }),
                Err(err) => json!({ "ok": false, "code": err.code, "message": err.message }),
            },
        );
    }
    Ok(json!({ "results": results }))
}
