use std::collections::BTreeSet;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::gate_read;
use crate::host::{Host, HostError, encode};
use crate::manifest::{ID, SERVICE};
use crate::open_gate::{SessionName, failure, room_sessions, submit_op};
use crate::ops::{PluginState, Principal};
use crate::ops_api::StoredArgs;
use crate::rest::{Classified, Normalised, classify, normalise};
use crate::rest_card::describe;
use crate::store::{load_issues, load_prs, load_repos};

const BODY_LIMIT: usize = 1024 * 1024;

#[derive(Debug, Deserialize)]
pub(crate) struct GithubApiReq {
    #[serde(default)]
    method: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    query: Value,
    #[serde(default)]
    body: Value,
    #[serde(skip)]
    reply: Reply,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) enum Reply {
    #[default]
    Rest,
    PrEdit,
}

impl GithubApiReq {
    pub(crate) fn new(method: &str, path: String, body: Value) -> Self {
        Self {
            method: method.to_owned(),
            path,
            query: Value::Null,
            body,
            reply: Reply::Rest,
        }
    }

    pub(crate) fn pr_edit(path: String, body: Value) -> Self {
        Self {
            reply: Reply::PrEdit,
            ..Self::new("PATCH", path, body)
        }
    }
}

pub(crate) struct Request<'a> {
    pub ids: (&'a str, &'a str),
    pub norm: &'a Normalised,
    pub group: &'static str,
    pub kind: String,
    pub reply: Reply,
}

pub(crate) async fn github_api(
    state: &PluginState,
    host: Arc<dyn Host>,
    principal: &Principal,
    req: GithubApiReq,
) -> Result<Value, HostError> {
    let Principal::Session {
        session_id,
        room_id,
    } = principal
    else {
        return Err(HostError::new("forbidden", "github api is a session tool"));
    };
    let norm = normalise(&req.method, &req.path, &req.query, &req.body)?;
    if norm.body.to_string().len() > BODY_LIMIT {
        return Err(HostError::new("invalid", "the request body is over 1 MiB"));
    }
    let ids = (session_id.as_str(), room_id.as_str());
    if norm.method == "GET" {
        gate_read::read(state, host, ids, &norm).await
    } else {
        write(&host, ids, &norm, req.reply).await
    }
}

pub(crate) async fn room_repos(host: &dyn Host, room_id: &str) -> Result<Vec<String>, HostError> {
    Ok(load_repos(host)
        .await?
        .values()
        .filter(|r| r.room_id == room_id)
        .map(|r| r.repo.to_ascii_lowercase())
        .collect())
}

pub(crate) async fn check_scope(
    host: &dyn Host,
    room_id: &str,
    norm: &Normalised,
) -> Result<(), HostError> {
    let mine = room_repos(host, room_id).await?;
    let allowed = match norm.segments().as_slice() {
        ["repos", ..] => norm.repo().is_some_and(|repo| mine.contains(&repo)),
        ["orgs" | "users", owner, ..] => mine
            .iter()
            .any(|repo| repo.split('/').next() == Some(*owner)),
        _ => false,
    };
    if allowed {
        return Ok(());
    }
    Err(HostError::new(
        "forbidden",
        format!(
            "writes are only allowed on repositories registered to your room, or on /orgs/<owner> and /users/<owner> of their owners; {} is outside",
            norm.path
        ),
    ))
}

async fn write(
    host: &Arc<dyn Host>,
    ids: (&str, &str),
    norm: &Normalised,
    reply: Reply,
) -> Result<Value, HostError> {
    check_scope(host.as_ref(), ids.1, norm).await?;
    let sessions = room_sessions(host.as_ref(), ids.1).await?;
    let name = sessions
        .iter()
        .find(|s| s.id == ids.0)
        .map(|s| s.name.as_str())
        .ok_or_else(|| HostError::new("session_not_found", "your session is not in the room"))?;
    let class = classify(norm, name);
    if class.opens_pr() {
        return Ok(json!({
            "sent": false,
            "message": "Nothing was sent. To open a PR use the pr tool with action open: it opens the PR from your branch and also tracks it, so you are woken on CI, review and merge changes."
        }));
    }
    let owned = match class.number {
        Some(number) => owns(host.as_ref(), ids.0, (norm, number), &sessions).await?,
        None => true,
    };
    let request = Request {
        ids,
        norm,
        group: class.group,
        kind: class.kind(owned),
        reply,
    };
    submit(host.as_ref(), &request).await
}

fn descendants(sessions: &[SessionName], root: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::from([root.to_owned()]);
    loop {
        let before = found.len();
        for session in sessions {
            if session.parent.as_ref().is_some_and(|p| found.contains(p)) {
                found.insert(session.id.clone());
            }
        }
        if found.len() == before {
            return found;
        }
    }
}

async fn owns(
    host: &dyn Host,
    session_id: &str,
    item: (&Normalised, i64),
    sessions: &[SessionName],
) -> Result<bool, HostError> {
    let (norm, number) = item;
    let repo = norm.repo().unwrap_or_default();
    let mine = descendants(sessions, session_id);
    let same = |found: &str, found_number: i64| {
        found_number == number && found.eq_ignore_ascii_case(&repo)
    };
    let by_pr = load_prs(host)
        .await?
        .values()
        .any(|p| same(&p.pr.repo, p.pr.number) && mine.contains(&p.session_id));
    let by_issue = load_issues(host)
        .await?
        .values()
        .any(|i| same(&i.issue.repo, i.issue.number) && mine.contains(&i.session_id));
    Ok(by_pr || by_issue)
}

pub(crate) async fn submit_edit(
    host: &dyn Host,
    ids: (&str, &str),
    item: (&Normalised, i64),
    shown: (String, Value, Value),
) -> Result<Value, HostError> {
    let sessions = room_sessions(host, ids.1).await?;
    let owned = owns(host, ids.0, item, &sessions).await?;
    let class = Classified {
        group: "edit",
        number: Some(item.1),
    };
    submit_payload(host, ids, &class.kind(owned), shown).await
}

pub(crate) async fn submit(host: &dyn Host, req: &Request<'_>) -> Result<Value, HostError> {
    let (summary, card) = describe(req.norm, req.group);
    let args = match req.reply {
        Reply::Rest => encode(req.norm)?,
        Reply::PrEdit => encode(&StoredArgs::PrEdit {
            pr_edit: req.norm.clone(),
        })?,
    };
    submit_payload(host, req.ids, &req.kind, (summary, card, args)).await
}

async fn submit_payload(
    host: &dyn Host,
    ids: (&str, &str),
    kind: &str,
    shown: (String, Value, Value),
) -> Result<Value, HostError> {
    let (summary, card, args) = shown;
    let payload = json!({
        "kind": kind,
        "class": "delegated",
        "room_id": ids.1,
        "actor_session": ids.0,
        "plugin_id": ID,
        "execute_service": SERVICE,
        "summary": summary,
        "card": card,
        "args": args,
    });
    let op = submit_op(host, payload).await?;
    match op.result {
        Some(result) if op.state == "done" && result.ok => Ok(result.output),
        Some(result) => Err(failure(result)),
        None => {
            let who = decider_name(host, ids.1, op.decider.as_ref()).await;
            Ok(json!({
                "op_id": op.id,
                "state": op.state,
                "message": format!("waiting for {who} to decide; you are woken when it is decided"),
            }))
        }
    }
}

async fn decider_name(host: &dyn Host, room_id: &str, decider: Option<&Value>) -> String {
    let kind = decider.and_then(|d| d["kind"].as_str());
    let session = decider.and_then(|d| d["session"].as_str());
    match (kind, session) {
        (Some("owner"), _) => "the owner".to_owned(),
        (Some("session"), Some(id)) => room_sessions(host, room_id)
            .await
            .ok()
            .and_then(|all| all.into_iter().find(|s| s.id == id))
            .map_or_else(|| id.to_owned(), |s| s.name),
        _ => "a session with authority".to_owned(),
    }
}
