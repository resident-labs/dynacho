use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};

use crate::host::{Host, HostError, call_json, call_void, encode};
use crate::models::Baseline;

pub(crate) const NAMESPACE: &str = "dyna_prompt_diff";

pub(crate) fn baseline_key(session_id: &str) -> String {
    format!("baseline/{session_id}")
}

pub(crate) async fn load_baseline<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: baseline_key(session_id),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    Ok(res
        .value
        .and_then(|value| serde_json::from_value::<Baseline>(value).ok())
        .map(|baseline| baseline.text))
}

pub(crate) async fn save_baseline<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    text: &str,
) -> Result<(), HostError> {
    let req = KvPutReq {
        namespace: NAMESPACE.to_owned(),
        key: baseline_key(session_id),
        value: encode(&Baseline {
            text: text.to_owned(),
        })?,
    };
    call_void(host, services::STORAGE, "kv_put", &req).await
}
