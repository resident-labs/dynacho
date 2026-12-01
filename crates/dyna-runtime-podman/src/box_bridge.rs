use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api;
use crate::client;
use crate::host::{Gate, Host, HostError, encode};

#[derive(Debug, Deserialize)]
pub(crate) struct BoxEnsureReq {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BoxEnsureRes {
    pub session_id: String,
    pub host_id: String,
    pub ready: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct BoxCallServiceReq {
    pub session_id: String,
    pub service: String,
    pub method: String,
    #[serde(default)]
    pub payload: Value,
}

pub(crate) async fn box_ensure<H: Host>(
    host: &H,
    gate: &Gate,
    request: BoxEnsureReq,
) -> Result<Value, HostError> {
    validate_segment("session_id", &request.session_id)?;
    let config = api::load_config(host).await?;
    let record = api::ensure_box_ready(host, gate, &config, &request.session_id, None).await?;
    api::renew_reservation(host, &record.reservation_id).await;
    encode(&BoxEnsureRes {
        session_id: request.session_id,
        host_id: record.host_id,
        ready: true,
    })
}

pub(crate) async fn box_call_service<H: Host>(
    host: &H,
    gate: &Gate,
    request: BoxCallServiceReq,
) -> Result<Value, HostError> {
    validate_segment("session_id", &request.session_id)?;
    validate_segment("service", &request.service)?;
    validate_segment("method", &request.method)?;
    let config = api::load_config(host).await?;
    let record = api::ensure_box_ready(host, gate, &config, &request.session_id, None).await?;
    api::renew_reservation(host, &record.reservation_id).await;
    let action = format!("service/{}/{}", request.service, request.method);
    let url = client::box_endpoint(record.local_port, &request.session_id, &action);
    let result =
        client::post_json::<_, _, Value>(host, &record.token, &url, &request.payload).await;
    api::renew_reservation(host, &record.reservation_id).await;
    result
}

fn validate_segment(field: &str, value: &str) -> Result<(), HostError> {
    if value.is_empty()
        || matches!(value, "." | "..")
        || value
            .chars()
            .any(|ch| matches!(ch, '/' | '?' | '#') || ch.is_whitespace() || ch.is_control())
    {
        return Err(HostError::new(
            "invalid_input",
            format!(
                "{field} must be non-empty without '/', '?', '#', whitespace, or control characters"
            ),
        ));
    }
    Ok(())
}
