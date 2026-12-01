use nacho_contracts::services;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::host::{Host, HostError, call_json, decode};
use crate::manifest::OPS_SERVICE;

const GITHUB_SERVICE: &str = "service.dyna_github";

#[derive(Deserialize)]
pub(crate) struct Item {
    repo: String,
    number: i64,
    url: String,
}

impl Item {
    pub(crate) fn label(&self) -> String {
        format!("{}#{}", self.repo, self.number)
    }

    pub(crate) fn url(&self) -> &str {
        &self.url
    }
}

#[derive(Deserialize)]
struct PrList {
    prs: Vec<Item>,
}

#[derive(Deserialize)]
struct IssueList {
    issues: Vec<Item>,
}

#[derive(Deserialize)]
struct QuestionList {
    questions: Vec<Question>,
}

#[derive(Deserialize)]
struct Question {
    session_id: String,
    #[serde(default)]
    blocked: bool,
    state: String,
}

#[derive(Deserialize)]
struct OpenUrlPayload {
    url: String,
}

pub(crate) struct Held {
    pub(crate) prs: Vec<Item>,
    pub(crate) issues: Vec<Item>,
    pub(crate) blocked: bool,
}

pub(crate) async fn load<H: Host + ?Sized>(host: &H, room_id: &str, session_id: &str) -> Held {
    let req = json!({ "room_id": room_id, "session_id": session_id, "all": false });
    let prs: Result<PrList, _> = call_json(host, GITHUB_SERVICE, "pr_list", &req).await;
    let issues: Result<IssueList, _> = call_json(host, GITHUB_SERVICE, "issue_list", &req).await;
    let questions = call_json::<_, _, QuestionList>(
        host,
        OPS_SERVICE,
        "question_list",
        &json!({ "room_id": room_id }),
    )
    .await;
    Held {
        prs: prs.map(|list| list.prs).unwrap_or_default(),
        issues: issues.map(|list| list.issues).unwrap_or_default(),
        blocked: questions.is_ok_and(|list| {
            list.questions
                .iter()
                .any(|q| q.session_id == session_id && q.state == "pending" && q.blocked)
        }),
    }
}

pub(crate) async fn open_url<H: Host + ?Sized>(
    host: &H,
    payload: Value,
) -> Result<Value, HostError> {
    let OpenUrlPayload { url } = decode(payload)?;
    let req = json!({ "url": url });
    call_json::<_, _, Value>(host, services::BROWSER_AUTH, "open_url", &req).await
}
