use nacho_contracts::runtime::{METHOD_SANDBOX_ENSURE, SandboxEnsureReq, SandboxEnsureRes};
use nacho_contracts::services::RUNTIMES;
use sandbox_binding::{LookupError, bound_runtime_id, registered_runtime_service};

use crate::host::{Host, HostError, call_json};

pub(crate) async fn is_bound(host: &dyn Host, session_id: &str) -> Result<bool, HostError> {
    Ok(bound_runtime_id(
        |svc, method, input| host.call(svc, method, input),
        session_id,
    )
    .await?
    .is_some())
}

pub(crate) async fn ensure(
    host: &dyn Host,
    session_id: &str,
    require_box: bool,
) -> Result<String, HostError> {
    if !is_bound(host, session_id).await? {
        return Err(HostError::new(
            "sandbox_required",
            "this session has no real sandbox bound; local execution is disabled",
        ));
    }
    let sandbox: SandboxEnsureRes = call_json(
        host,
        RUNTIMES,
        METHOD_SANDBOX_ENSURE,
        &SandboxEnsureReq {
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    if !sandbox.ready {
        return Err(HostError::new(
            "sandbox_unavailable",
            "the sandbox is not ready",
        ));
    }
    if require_box && sandbox.instance_id.as_deref().is_none_or(str::is_empty) {
        return Err(HostError::new(
            "boxed_tools_need_box",
            "JavaScript tools require a provisioned Linux session box, not host fallback or an isolate.",
        ));
    }
    registered_runtime_service(
        |svc, method, input| host.call(svc, method, input),
        &sandbox.runtime_id,
    )
    .await?
    .ok_or_else(|| {
        HostError::new(
            "sandbox_unavailable",
            format!(
                "the execution sandbox '{}' is not registered",
                sandbox.runtime_id
            ),
        )
    })
}

impl From<LookupError<HostError>> for HostError {
    fn from(err: LookupError<HostError>) -> Self {
        match err {
            LookupError::Call(err) => err,
            LookupError::Decode(err) => Self::new("deserialize", err.to_string()),
        }
    }
}
