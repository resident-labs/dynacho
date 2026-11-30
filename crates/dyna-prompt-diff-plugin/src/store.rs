use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes};

use crate::host::{Host, HostError, call_json, encode};
use crate::models::Baseline;

pub(crate) const NAMESPACE: &str = "dyna_prompt_diff";
const MAX_CAS_ATTEMPTS: usize = 16;

pub(crate) fn baseline_key(session_id: &str) -> String {
    format!("baseline/{session_id}")
}

pub(crate) async fn load_baseline<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(Option<String>, u64), HostError> {
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: baseline_key(session_id),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    let text = res
        .value
        .and_then(|value| serde_json::from_value::<Baseline>(value).ok())
        .map(|baseline| baseline.text);
    Ok((text, res.version))
}

pub(crate) async fn put_baseline<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    text: &str,
    expected_version: u64,
) -> Result<bool, HostError> {
    let op = KvBatchOp::Put {
        namespace: NAMESPACE.to_owned(),
        key: baseline_key(session_id),
        value: encode(&Baseline {
            text: text.to_owned(),
        })?,
        expected_version: Some(expected_version),
    };
    let res: KvBatchRes = call_json(
        host,
        services::STORAGE,
        "kv_batch",
        &KvBatchReq { ops: vec![op] },
    )
    .await?;
    Ok(res.applied)
}

pub(crate) async fn overwrite_baseline<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    text: &str,
) -> Result<(), HostError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let (_, version) = load_baseline(host, session_id).await?;
        if put_baseline(host, session_id, text, version).await? {
            return Ok(());
        }
    }
    Err(HostError::new(
        "cas_conflict",
        format!(
            "saving {NAMESPACE}/{} exceeded {MAX_CAS_ATTEMPTS} CAS attempts",
            baseline_key(session_id)
        ),
    ))
}
