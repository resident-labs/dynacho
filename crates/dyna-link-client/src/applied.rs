use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::host::{Host, HostError, call_json};
use crate::manifest::ID;

const NAMESPACE: &str = ID;
const KEY: &str = "applied_step";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AppliedStep {
    pub turn_id: u64,
    pub step: u32,
}

pub(crate) async fn load<H: Host + ?Sized>(host: &H) -> Option<AppliedStep> {
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: KEY.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req)
        .await
        .ok()?;
    serde_json::from_value(res.value?).ok()
}

pub(crate) async fn save<H: Host + ?Sized>(host: &H, step: AppliedStep) -> Result<(), HostError> {
    let req = KvPutReq {
        namespace: NAMESPACE.to_owned(),
        key: KEY.to_owned(),
        value: serde_json::to_value(step)
            .map_err(|err| HostError::new("serialize", err.to_string()))?,
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_put", &req)
        .await
        .map(|_| ())
}
