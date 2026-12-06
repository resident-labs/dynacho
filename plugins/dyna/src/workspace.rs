use nacho_contracts::services;
use serde_json::json;

use crate::host::{Host, HostError, call_void};

pub(crate) async fn clear_bound_sandbox<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(), HostError> {
    call_void(
        host,
        services::RUNTIMES,
        "unpin_compute",
        &json!({ "session_id": session_id }),
    )
    .await
}
