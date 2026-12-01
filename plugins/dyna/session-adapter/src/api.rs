use dyna_session_contracts::{SESSION_INBOX, SESSION_TREE};
use serde_json::Value;

use crate::host::{Host, HostError};
use crate::{inbox, tree};

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    match service {
        SESSION_TREE => tree::dispatch(host, method, input).await,
        SESSION_INBOX => inbox::dispatch(host, method, input).await,
        _ => Err(HostError::new(
            "unknown_service",
            format!("unsupported service {service}.{method}"),
        )),
    }
}
