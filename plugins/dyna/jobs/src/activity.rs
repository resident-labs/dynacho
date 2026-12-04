use nacho_contracts::services;
use nacho_contracts::session::AppendEventReq;
use serde_json::json;

use crate::host::{Host, call_void};
use crate::store::{Job, JobState};
use crate::text::format_duration;

pub(crate) async fn append(host: &dyn Host, job: &Job, text: String) {
    let req = AppendEventReq {
        session_id: job.session_id.clone(),
        kind: "activity".to_owned(),
        payload: json!({ "text": text }),
    };
    // The job row is authoritative; a missing activity row must not affect delivery.
    let _ = call_void(host, services::SESSION, "append_event", &req).await;
}

pub(crate) fn finished_text(job: &Job) -> String {
    let status = match (job.state, job.cause.as_deref()) {
        (JobState::Cancelled, _) => "cancelled",
        (JobState::Lost, _) => "lost",
        (_, Some("timeout")) => "timed out",
        (_, Some("launch" | "not_submitted")) => "failed to start",
        (JobState::Failed, _) => "failed",
        _ => "finished",
    };
    let elapsed = format_duration(job.ended_ms.unwrap_or(job.started_ms) - job.started_ms);
    let id = &job.id;
    match job.exit_code {
        Some(code) => format!("Job {id} {status} · exit {code} · {elapsed}"),
        None => format!("Job {id} {status} · {elapsed}"),
    }
}
