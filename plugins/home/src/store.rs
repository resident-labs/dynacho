use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use serde_json::Value;

use crate::host::{Host, HostError, call_json, decode, encode};

pub(crate) const NS_HOME: &str = "dyna_home_state";
pub(crate) const NOTICE_KEY: &str = "notice";

pub(crate) async fn notice<H: Host + ?Sized>(host: &H) -> Result<String, HostError> {
    let req = KvGetReq {
        namespace: NS_HOME.to_owned(),
        key: NOTICE_KEY.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    Ok(res.value.map(decode).transpose()?.unwrap_or_default())
}

pub(crate) async fn set_notice<H: Host + ?Sized>(host: &H, text: &str) -> Result<(), HostError> {
    let req = KvPutReq {
        namespace: NS_HOME.to_owned(),
        key: NOTICE_KEY.to_owned(),
        value: encode(text)?,
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_put", &req).await?;
    Ok(())
}
