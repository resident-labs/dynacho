use std::collections::BTreeMap;

use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvGetReq, KvGetRes};
use serde_json::Value;

use crate::host::{Host, HostError, call_json, encode};
use crate::models::CheckinState;

pub(crate) const NS_SESS: &str = "dyna_checkins_sess";

pub(crate) fn sess_key(session_id: &str) -> String {
    format!("sess:{session_id}")
}

pub(crate) async fn get_state<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<CheckinState, HostError> {
    let req = KvGetReq {
        namespace: NS_SESS.to_owned(),
        key: sess_key(session_id),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    match res.value {
        Some(value) => serde_json::from_value(value)
            .map_err(|err| HostError::new("storage_decode", err.to_string())),
        None => Ok(CheckinState::default()),
    }
}

pub(crate) async fn save_states<H: Host + ?Sized>(
    host: &H,
    updates: &BTreeMap<String, CheckinState>,
) -> Result<(), HostError> {
    if updates.is_empty() {
        return Ok(());
    }
    let ops = updates
        .iter()
        .map(|(session_id, next_state)| {
            Ok(KvBatchOp::Put {
                namespace: NS_SESS.to_owned(),
                key: sess_key(session_id),
                value: encode(next_state)?,
                expected_version: None,
            })
        })
        .collect::<Result<Vec<_>, HostError>>()?;
    call_json::<_, _, Value>(host, services::STORAGE, "kv_batch", &KvBatchReq { ops }).await?;
    Ok(())
}
