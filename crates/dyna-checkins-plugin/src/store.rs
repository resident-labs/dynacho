use std::collections::BTreeMap;

use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes};

use crate::host::{Host, HostError, call_json, encode};
use crate::models::CheckinState;

pub(crate) const NS_SESS: &str = "dyna_checkins_sess";
pub(crate) const MAX_CAS_ATTEMPTS: usize = 16;

pub(crate) fn sess_key(session_id: &str) -> String {
    format!("sess:{session_id}")
}

pub(crate) async fn get_state<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<(CheckinState, u64), HostError> {
    let req = KvGetReq {
        namespace: NS_SESS.to_owned(),
        key: sess_key(session_id),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    match res.value {
        Some(value) => {
            let parsed = serde_json::from_value(value)
                .map_err(|err| HostError::new("storage_decode", err.to_string()))?;
            Ok((parsed, res.version))
        }
        None => Ok((CheckinState::default(), 0)),
    }
}

pub(crate) async fn save_states_cas<H: Host + ?Sized>(
    host: &H,
    updates: &BTreeMap<String, CheckinState>,
) -> Result<(), HostError> {
    if updates.is_empty() {
        return Ok(());
    }
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut ops = Vec::with_capacity(updates.len());
        for (session_id, next_state) in updates {
            let (_, ver) = get_state(host, session_id).await?;
            ops.push(KvBatchOp::Put {
                namespace: NS_SESS.to_owned(),
                key: sess_key(session_id),
                value: encode(next_state)?,
                expected_version: Some(ver),
            });
        }
        let res: KvBatchRes =
            call_json(host, services::STORAGE, "kv_batch", &KvBatchReq { ops }).await?;
        if res.applied {
            return Ok(());
        }
    }
    Err(HostError::new(
        "cas_conflict",
        "checkins state update exceeded CAS retry attempts",
    ))
}
