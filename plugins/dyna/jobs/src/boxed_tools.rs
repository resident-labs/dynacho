use serde::Deserialize;
use serde_json::json;

use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::{LAUNCH_WINDOW_MS, TIMEOUT_CAP_MS};
use crate::shell::{self, BoxedBootstrap, Place};
use crate::store::{Job, JobKind};

const SERVICE: &str = "service.dyna_acp_agent";
pub(crate) const EXCLUDED_TOOLS: [&str; 2] = [crate::code::CODE_EXEC, crate::manifest::RUN_COMMAND];

pub(crate) async fn available(host: &dyn Host) -> bool {
    call_json(
        host,
        SERVICE,
        "boxed_tools_available",
        &serde_json::Value::Null,
    )
    .await
    .unwrap_or(false)
}

pub(crate) async fn tool_exclusions(
    host: &dyn Host,
    session_id: &str,
) -> Result<Vec<String>, HostError> {
    call_json(
        host,
        SERVICE,
        "boxed_tool_exclusions",
        &json!({ "session_id": session_id }),
    )
    .await
}

pub(crate) fn bootstrap_error() -> HostError {
    HostError::new(
        "boxed_tools_bootstrap",
        "Could not prepare the boxed tools credential; the sandbox requires Node.js.",
    )
}

pub(crate) async fn bootstrap(
    host: &dyn Host,
    job: &Job,
    place: Place<'_>,
    dir: &str,
) -> Result<Option<(BoxedBootstrap, i64)>, HostError> {
    let now = host.now_ms();
    let expires_at = now.saturating_add(LAUNCH_WINDOW_MS);
    let deadline = job.timeout_ms.map(|ms| job.started_ms.saturating_add(ms));
    let until = deadline.map_or(expires_at, |deadline| expires_at.min(deadline));
    let budget = until.saturating_sub(now);
    let wait = std::time::Duration::from_millis(u64::try_from(budget).unwrap_or(0));
    let command = format!(
        "node -e {} {} {until} {budget}",
        shell::quote(sandbox_codemode::BOXED_TOOLS_BOOTSTRAP),
        shell::quote(dir),
    );
    match tokio::time::timeout(wait, shell::boxed_tools_bootstrap(host, place, command)).await {
        Ok(out) => Ok(Some((out?, until))),
        Err(_) if deadline == Some(until) => Ok(None),
        Err(_) => Err(bootstrap_error()),
    }
}

pub(crate) async fn issue(
    host: &dyn Host,
    job: &Job,
    attempt: BoxedBootstrap,
    script: &str,
    exclusions: &[String],
) -> Result<String, HostError> {
    let excluded_tools: Vec<_> = EXCLUDED_TOOLS
        .into_iter()
        .chain(exclusions.iter().map(String::as_str))
        .collect();
    let ttl_ms = job
        .timeout_ms
        .unwrap_or(TIMEOUT_CAP_MS)
        .saturating_sub(host.now_ms().saturating_sub(job.started_ms))
        .clamp(1, TIMEOUT_CAP_MS);
    #[derive(Deserialize)]
    struct Grant {
        url: String,
    }
    let grant: Grant = call_json(
        host,
        SERVICE,
        "issue_boxed_run",
        &json!({
            "session_id": job.session_id, "run_id": job.id, "ttl_ms": ttl_ms,
            "bearer_sha256": attempt.digest, "excluded_tools": excluded_tools,
        }),
    )
    .await
    .map_err(|_| {
        HostError::new(
            "boxed_tools_issue",
            "Could not authorize boxed tools for this run.",
        )
    })?;
    Ok(format!(
        "export DYNA_BOXED_TOOLS_URL={} DYNA_BOXED_TOOLS_SOCKET={}; {script}",
        shell::quote(&grant.url),
        shell::quote(&attempt.socket_name)
    ))
}

pub(crate) async fn revoke(host: &dyn Host, job: &Job) {
    if job.kind == JobKind::BoxedScript {
        let _ = call_void(
            host,
            SERVICE,
            "revoke_boxed_run",
            &json!({ "session_id": job.session_id, "run_id": job.id }),
        )
        .await;
    }
}
