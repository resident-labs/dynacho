use dyna_session_contracts::{ComputeReady, TOPIC_COMPUTE_READY};
#[cfg(feature = "native")]
use nacho_contracts::compute::{SessionCapabilitiesRes, SessionComputeReq};
use nacho_contracts::compute::{ComputeCapability, ComputeEnsureReq, ComputeEnsureRes, ComputeTier};
use nacho_contracts::services::COMPUTE;

use crate::host::{Host, HostError, call_json, encode};

pub(crate) struct EnsuredSandbox {
    pub(crate) service: String,
    pub(crate) generation: Option<String>,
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
        && caps.capabilities.contains(&ComputeCapability::CodeExec)
        && caps.capabilities.contains(&ComputeCapability::ExecStream))
}

pub(crate) async fn ensure(
    host: &dyn Host,
    session_id: &str,
    require_box: bool,
) -> Result<EnsuredSandbox, HostError> {
    let required_capabilities = if require_box {
        vec![
            ComputeCapability::Shell,
            ComputeCapability::CodeExec,
            ComputeCapability::ExecStream,
        ]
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
    if ensured.tier >= ComputeTier::Container {
        emit_compute_ready(host, session_id, service, &ensured).await?;
    }
    Ok(EnsuredSandbox {
        service: service.to_owned(),
        generation: ensured.generation,
    })
}

async fn emit_compute_ready(
    host: &dyn Host,
    session_id: &str,
    service: &str,
    ensured: &ComputeEnsureRes,
) -> Result<(), HostError> {
    let provider_id = ensured.provider_id.trim();
    let generation = ensured
        .generation
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let workspace_id = ensured
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let (Some(generation), Some(workspace_id)) = (generation, workspace_id) else {
        return Err(HostError::new(
            "compute_unavailable",
            "the compute provider did not return a live container identity",
        ));
    };
    if provider_id.is_empty() {
        return Err(HostError::new(
            "compute_unavailable",
            "the compute provider did not return a provider id",
        ));
    }
    let ready = ComputeReady {
        session_id: session_id.to_owned(),
        provider_id: provider_id.to_owned(),
        service: service.to_owned(),
        generation: generation.to_owned(),
        workspace_id: workspace_id.to_owned(),
    };
    host.emit(TOPIC_COMPUTE_READY, encode(&ready)?).await?;
    Ok(())
}
