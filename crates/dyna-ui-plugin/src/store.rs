use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use serde_json::Value;

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::models::UiSelection;

pub(crate) const NS_UI: &str = "dyna_ui_state";
pub(crate) const SELECTION_KEY: &str = "selection";

pub(crate) async fn get_selection<H: Host + ?Sized>(host: &H) -> Result<UiSelection, HostError> {
    let req = KvGetReq {
        namespace: NS_UI.to_owned(),
        key: SELECTION_KEY.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    match res.value {
        Some(raw) => decode(raw),
        None => Ok(UiSelection::default()),
    }
}

pub(crate) async fn update_selection<H, F>(host: &H, update: F) -> Result<UiSelection, HostError>
where
    H: Host + ?Sized,
    F: FnOnce(&mut UiSelection),
{
    let mut current = get_selection(host).await?;
    update(&mut current);
    let req = KvPutReq {
        namespace: NS_UI.to_owned(),
        key: SELECTION_KEY.to_owned(),
        value: encode(&current)?,
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_put", &req).await?;
    Ok(current)
}
