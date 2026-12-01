use serde_json::Value;

use crate::host::{Host, HostError, decode, encode};
use crate::manifest::SERVICE;
use crate::models::{BridgePreModelRes, LinkEnvelope, StatusReq, StatusRes};
use crate::{handler, store};

pub(crate) async fn dispatch<H: Host + ?Sized>(
    host: &H,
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
    match method {
        "status" => {
            let req: StatusReq = decode(input)?;
            let text = store::load_baseline(host, &req.session_id).await?;
            encode(&StatusRes {
                tracked: text.is_some(),
                baseline_bytes: text.map_or(0, |t| t.len()),
            })
        }
        "link_pre_model" => {
            let envelope: LinkEnvelope = decode(input)?;
            let append = handler::link_pre_model(host, &envelope).await;
            encode(&BridgePreModelRes { append })
        }
        other => Err(HostError::new(
            "unknown_method",
            format!("unsupported method {SERVICE}.{other}"),
        )),
    }
}
