use serde::Deserialize;
use serde_json::json;

use crate::host::{Host, HostError, call_json, call_void};
use crate::manifest::TIMEOUT_CAP_MS;
use crate::shell::{self, BoxedBootstrap, Place};
use crate::store::{Job, JobKind};

const SERVICE: &str = "service.dyna_acp_agent";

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

pub(crate) fn bootstrap_error() -> HostError {
    HostError::new(
        "boxed_tools_bootstrap",
        "Could not prepare the boxed tools credential; the sandbox requires Node.js.",
    )
}

pub(crate) async fn bootstrap(
    host: &dyn Host,
    place: Place<'_>,
    dir: &str,
    expires_at: i64,
) -> Result<BoxedBootstrap, HostError> {
    let budget = expires_at.saturating_sub(host.now_ms());
    let command = format!(
        "node -e {} {} {expires_at} {budget}",
        shell::quote(sandbox_codemode::BOXED_TOOLS_BOOTSTRAP),
        shell::quote(dir),
    );
    shell::boxed_tools_bootstrap(host, place, command).await
}

pub(crate) async fn issue(
    host: &dyn Host,
    job: &Job,
    attempt: BoxedBootstrap,
    script: &str,
) -> Result<String, HostError> {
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
            "bearer_sha256": attempt.digest, "excluded_tools": [crate::code::CODE_EXEC],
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
