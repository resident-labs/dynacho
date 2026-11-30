use nacho_contracts::services;
use nacho_contracts::storage::{KvBatchOp, KvBatchReq, KvBatchRes, KvGetReq, KvGetRes};

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::models::UiSelection;

pub(crate) const NS_UI: &str = "dyna_ui_state";
pub(crate) const SELECTION_KEY: &str = "selection";
pub(crate) const MAX_CAS_ATTEMPTS: usize = 8;

pub(crate) struct Versioned<T> {
    pub value: T,
    pub version: u64,
}

pub(crate) async fn get_selection<H: Host + ?Sized>(
    host: &H,
) -> Result<Versioned<UiSelection>, HostError> {
    let req = KvGetReq {
        namespace: NS_UI.to_owned(),
        key: SELECTION_KEY.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    match res.value {
        Some(raw) => Ok(Versioned {
            value: decode(raw)?,
            version: res.version,
        }),
        None => Ok(Versioned {
            value: UiSelection::default(),
            version: 0,
        }),
    }
}

pub(crate) async fn update_selection<H, F>(
    host: &H,
    mut update: F,
) -> Result<UiSelection, HostError>
where
    H: Host + ?Sized,
    F: FnMut(&mut UiSelection),
{
    for _ in 0..MAX_CAS_ATTEMPTS {
        let mut current = get_selection(host).await?;
        update(&mut current.value);
        let op = KvBatchOp::Put {
            namespace: NS_UI.to_owned(),
            key: SELECTION_KEY.to_owned(),
            value: encode(&current.value)?,
            expected_version: Some(current.version),
        };
        let batch = KvBatchReq { ops: vec![op] };
        let res: KvBatchRes = call_json(host, services::STORAGE, "kv_batch", &batch).await?;
        if res.applied {
            return Ok(current.value);
        }
    }
    Err(HostError::new(
        "cas_conflict",
        format!("ui selection exceeded {MAX_CAS_ATTEMPTS} CAS retries"),
    ))
}
