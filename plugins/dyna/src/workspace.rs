use nacho_contracts::compute::ComputeSessionReq;
use nacho_contracts::services;

use crate::host::{Host, HostError, call_void};
use crate::runtime_route::{LOCAL_LOOP_RUNTIME, ResolvedAssignment};

pub(crate) async fn clear_bound_sandbox<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    assignment: &ResolvedAssignment,
) -> Result<(), HostError> {
    if assignment.runtime_id != LOCAL_LOOP_RUNTIME {
        return Err(HostError::new(
            "remote_compute_clear_unsupported",
            format!(
                "remote compute disposal is not supported for '{}' loop sessions",
                assignment.runtime_id
            ),
        ));
    }
    let request = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    call_void(host, services::COMPUTE, "clear", &request).await
}
