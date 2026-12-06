use nacho_contracts::compute::UnpinSessionReq;
use nacho_contracts::runtime::METHOD_UNPIN_COMPUTE;
use nacho_contracts::services;

use crate::host::{Host, HostError, call_void};

pub(crate) async fn clear_bound_sandbox<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    let req = UnpinSessionReq {
        session_id: session_id.to_owned(),
    };
    call_void(host, services::RUNTIMES, METHOD_UNPIN_COMPUTE, &req).await
}
