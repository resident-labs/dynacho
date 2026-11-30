use nacho_contracts::services;
use nacho_contracts::tools::CancelTurnReq;
use serde_json::Value;

use crate::api::load_box;
use crate::client;
use crate::host::{Host, HostError};

/// Stops the running turn inside the thread's box. A thread without a box has
/// nothing to stop.
pub(crate) async fn cancel_turn<H: Host>(
    host: &H,
    request: CancelTurnReq,
) -> Result<Value, HostError> {
    let Some(record) = load_box(host, &request.session_id).await? else {
        return Ok(Value::Null);
    };
    let action = format!("service/{}/cancel_turn", services::LOOP);
    let url = client::box_endpoint(record.local_port, &request.session_id, &action);
    client::post_json::<_, _, Value>(host, &record.token, &url, &request).await?;
    Ok(Value::Null)
}
