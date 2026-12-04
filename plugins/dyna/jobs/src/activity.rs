use nacho_contracts::services;
use nacho_contracts::session::AppendEventReq;
use serde_json::json;

use crate::host::{Host, call_void};
use crate::store::Job;

pub(crate) async fn append(host: &dyn Host, job: &Job, text: String) {
    let req = AppendEventReq {
        session_id: job.session_id.clone(),
        kind: "activity".to_owned(),
        payload: json!({ "text": text }),
    };
    let _ = call_void(host, services::SESSION, "append_event", &req).await;
}
