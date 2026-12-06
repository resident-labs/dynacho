use nacho_contracts::compute::ComputeSessionReq;
use nacho_contracts::services;

use crate::host::{Host, HostError, call_void};
use crate::runtime_route::{LOCAL_LOOP_RUNTIME, ResolvedAssignment};

const CLOUDFLARE_LOOP_RUNTIME: &str = "cloudflare";
const CLOUDFLARE_COMPUTE_SERVICE: &str = "service.compute.cloudflare";

pub(crate) async fn clear_bound_sandbox<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    assignment: &ResolvedAssignment,
) -> Result<(), HostError> {
    let request = ComputeSessionReq {
        session_id: session_id.to_owned(),
    };
    match assignment.runtime_id.as_str() {
        LOCAL_LOOP_RUNTIME => call_void(host, services::COMPUTE, "clear", &request).await,
        CLOUDFLARE_LOOP_RUNTIME => {
            call_void(host, CLOUDFLARE_COMPUTE_SERVICE, "clear", &request).await
        }
        other => Err(HostError::new(
            "remote_compute_clear_unsupported",
            format!("remote compute disposal is not supported for '{other}' loop sessions"),
        )),
    }
}
