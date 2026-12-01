use serde::Deserialize;
use serde_json::json;

use crate::chat::host::join3;
use crate::host::{Host, call_json};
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

#[derive(Default)]
pub(crate) struct Held {
    pub(crate) prs: Vec<Item>,
    pub(crate) issues: Vec<Item>,
    pub(crate) blocked: bool,
}

pub(crate) async fn load<H: Host + ?Sized>(host: &H, room_id: &str, session_id: &str) -> Held {
    let req = json!({ "room_id": room_id, "session_id": session_id, "all": false });
    let q_req = json!({ "room_id": room_id });
    let (prs, issues, questions) = join3(
        call_json::<_, _, PrList>(host, GITHUB_SERVICE, "pr_list", &req),
        call_json::<_, _, IssueList>(host, GITHUB_SERVICE, "issue_list", &req),
        call_json::<_, _, QuestionList>(host, OPS_SERVICE, "question_list", &q_req),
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
