use std::collections::HashMap;
use std::sync::Mutex;

use dyna_session_contracts::{ComputeReady, TOPIC_COMPUTE_READY};
#[cfg(feature = "native")]
use nacho_contracts::compute::{SessionCapabilitiesRes, SessionComputeReq};
use nacho_contracts::compute::{ComputeCapability, ComputeEnsureReq, ComputeEnsureRes, ComputeTier};
use nacho_contracts::services::COMPUTE;
use tokio::sync::watch;

use crate::host::{Host, HostError, call_json, encode};

const WORKSPACE_LOST_MSG: &str = "The compute workspace was lost and has been reset. Uncommitted work in compute is gone; the next call will re-hydrate the room's repos.";

type EnsureOutcome = Option<Result<EnsuredSandbox, HostError>>;

#[derive(Clone)]
pub(crate) struct EnsuredSandbox {
    pub(crate) service: String,
    pub(crate) generation: Option<String>,
}

struct PendingEnsure {
    session_id: String,
    rx: watch::Receiver<EnsureOutcome>,
    abort: tokio::task::AbortHandle,
}

impl Drop for PendingEnsure {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

#[derive(Default)]
pub(crate) struct PendingEnsures(Mutex<HashMap<String, PendingEnsure>>);

impl PendingEnsures {
    pub(crate) fn start(
        &self,
        host: &dyn Host,
        job_id: &str,
        session_id: &str,
        require_box: bool,
    ) -> watch::Receiver<EnsureOutcome> {
        let mut map = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(existing) = map.get(job_id) {
            return existing.rx.clone();
        }
        let (tx, rx) = watch::channel(None);
        let owner_host = host.clone_host();
        let sid = session_id.to_owned();
        let handle = tokio::spawn(async move {
            let outcome = ensure(owner_host.as_ref(), &sid, require_box).await;
            tx.send_replace(Some(outcome));
        });
        map.insert(
            job_id.to_owned(),
            PendingEnsure {
                session_id: session_id.to_owned(),
                rx: rx.clone(),
                abort: handle.abort_handle(),
            },
        );
        rx
    }

    pub(crate) fn get(&self, job_id: &str) -> Option<watch::Receiver<EnsureOutcome>> {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(job_id)
            .map(|entry| entry.rx.clone())
    }

    pub(crate) fn remove(&self, job_id: &str) {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .remove(job_id);
    }

    pub(crate) fn cancel_session(&self, session_id: &str) {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .retain(|_, entry| entry.session_id != session_id);
    }

    pub(crate) fn cancel_all(&self) {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clear();
    }
}

pub(crate) async fn wait_ensure(
    rx: &mut watch::Receiver<EnsureOutcome>,
) -> Result<EnsuredSandbox, HostError> {
    loop {
        if let Some(outcome) = rx.borrow().clone() {
            return outcome;
        }
        if rx.changed().await.is_err() {
            return Err(HostError::new(
                "compute_admission_unknown",
                "compute admission ended without a result; retry the command",
            ));
        }
    }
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
    let ensured: ComputeEnsureRes = match call_json(
        host,
        COMPUTE,
        "ensure",
        &ComputeEnsureReq {
            session_id: session_id.to_owned(),
            min_tier: Some(ComputeTier::Container),
            required_capabilities,
        },
    )
    .await
    {
        Ok(ensured) => ensured,
        Err(err) if err.code == "workspace_lost_unexpectedly" => {
            return Err(HostError::new(
                "workspace_lost_unexpectedly",
                WORKSPACE_LOST_MSG,
            ));
        }
        Err(err) => return Err(err),
    };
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
