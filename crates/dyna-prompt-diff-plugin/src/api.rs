use dyna_caller::CallerPolicy;
use serde_json::Value;

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::SERVICE;
use crate::models::{StatusReq, StatusRes};
use crate::store;

const STATUS_CALLERS: &[&str] = &["nacho.host", "dyna.owner", "dyna.rooms"];

pub fn caller_policy() -> CallerPolicy {
    CallerPolicy::new().allow("status", STATUS_CALLERS)
}

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
    caller: Option<&str>,
    service: &str,
    method: &str,
    input: Value,
) -> Result<Value, HostError> {
    if service != SERVICE {
        return Err(HostError::new(
            "unknown_service",
            format!("unsupported service {service}.{method}"),
        ));
    }
    caller_policy()
        .check(caller, method)
        .map_err(|err| HostError::new("forbidden", err.to_string()))?;
    match method {
        "status" => {
            let req: StatusReq = decode(input)?;
            let (text, _) = store::load_baseline(host, &req.session_id).await?;
            encode(&StatusRes {
                tracked: text.is_some(),
                baseline_bytes: text.map_or(0, |t| t.len()),
            })
        }
        other => Err(HostError::new(
            "unknown_method",
            format!("unsupported method {SERVICE}.{other}"),
        )),
    }
}
