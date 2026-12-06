#[cfg(feature = "native")]
use nacho_contracts::compute::{SessionCapabilitiesRes, SessionComputeReq};
use nacho_contracts::compute::{ComputeCapability, ComputeEnsureReq, ComputeEnsureRes, ComputeTier};
use nacho_contracts::services::COMPUTE;

use crate::host::{Host, HostError, call_json};

pub(crate) struct EnsuredSandbox {
    pub(crate) service: String,
    pub(crate) generation: Option<String>,
}

#[cfg(feature = "native")]
pub(crate) async fn is_bound(host: &dyn Host, session_id: &str) -> Result<bool, HostError> {
    let caps: SessionCapabilitiesRes = call_json(
        host,
        COMPUTE,
        "capabilities",
        &SessionComputeReq {
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    Ok(caps.capabilities.contains(&ComputeCapability::Shell))
}

#[cfg(feature = "native")]
pub(crate) async fn has_boxed_capabilities(
    host: &dyn Host,
    session_id: &str,
) -> Result<bool, HostError> {
    let caps: SessionCapabilitiesRes = call_json(
        host,
        COMPUTE,
        "capabilities",
        &SessionComputeReq {
            session_id: session_id.to_owned(),
        },
    )
    .await?;
    Ok(caps.capabilities.contains(&ComputeCapability::Shell)
        && caps.capabilities.contains(&ComputeCapability::CodeExec))
}

pub(crate) async fn ensure(
    host: &dyn Host,
    session_id: &str,
    require_box: bool,
) -> Result<EnsuredSandbox, HostError> {
    let required_capabilities = if require_box {
        vec![ComputeCapability::Shell, ComputeCapability::CodeExec]
    } else {
        vec![ComputeCapability::Shell]
    };
    let ensured: ComputeEnsureRes = call_json(
        host,
        COMPUTE,
        "ensure",
        &ComputeEnsureReq {
            session_id: session_id.to_owned(),
            min_tier: Some(ComputeTier::Container),
            required_capabilities,
        },
    )
    .await?;
    if require_box && ensured.tier < ComputeTier::Container {
        return Err(HostError::new(
            "boxed_tools_need_box",
            "JavaScript tools require a provisioned Linux session box, not host fallback or an isolate.",
        ));
    }
    let service = ensured.service.trim();
    if service.is_empty() {
        return Err(HostError::new(
            "compute_unavailable",
            "the compute provider did not return an execution service",
        ));
    }
    Ok(EnsuredSandbox {
        service: service.to_owned(),
        generation: ensured.generation,
    })
}
