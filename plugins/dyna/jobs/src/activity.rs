use dyna_session_contracts::{
    DeliverReq, GetNodeReq, METHOD_DELIVER, METHOD_GET_NODE, SESSION_INBOX, SESSION_TREE,
    SessionTreeNode,
};
use nacho_contracts::services;
use nacho_contracts::session::AppendEventReq;
use serde_json::json;

use crate::host::{Host, call_json, call_void};
use crate::store::Job;

pub(crate) fn background_text(job: &Job) -> String {
    format!("Job {} moved to the background", job.id)
}

pub(crate) async fn append(host: &dyn Host, job: &Job, text: String) {
    let req = AppendEventReq {
        session_id: job.session_id.clone(),
        kind: "activity".to_owned(),
        payload: json!({ "text": text }),
    };
    let _ = call_void(host, services::SESSION, "append_event", &req).await;
}

pub(crate) async fn notify_background(host: &dyn Host, job: &Job) {
    let node: Result<SessionTreeNode, _> = call_json(
        host,
        SESSION_TREE,
        METHOD_GET_NODE,
        &GetNodeReq {
            session_id: job.session_id.clone(),
        },
    )
    .await;
    let Ok(node) = node else { return };
    if node.scope_id.trim().is_empty() {
        return;
    }
    let req = DeliverReq {
        scope_id: Some(node.scope_id),
        text: background_text(job),
        kind: "job".to_owned(),
        wake: false,
        dedupe_key: Some(format!("job-background:{}", job.id)),
        ..DeliverReq::default()
    };
    let _ = call_void(host, SESSION_INBOX, METHOD_DELIVER, &req).await;
}
