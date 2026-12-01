use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvPutReq};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::host::{Host, HostError, call_json, call_void, encode};
use crate::models::{Baseline, StepAnswer};

pub(crate) const NAMESPACE: &str = "dyna_prompt_diff";

pub(crate) fn baseline_key(session_id: &str) -> String {
    format!("baseline/{session_id}")
}

pub(crate) fn last_key(session_id: &str) -> String {
    format!("last/{session_id}")
}

pub(crate) async fn load_baseline<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<String>, HostError> {
    let baseline: Option<Baseline> = load(host, &baseline_key(session_id)).await?;
    Ok(baseline.map(|baseline| baseline.text))
}

pub(crate) async fn save_baseline<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    text: &str,
) -> Result<(), HostError> {
    save(
        host,
        &baseline_key(session_id),
        &Baseline {
            text: text.to_owned(),
        },
    )
    .await
}

pub(crate) async fn load_last<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Option<StepAnswer>, HostError> {
    load(host, &last_key(session_id)).await
}

pub(crate) async fn save_last<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
    answer: &StepAnswer,
) -> Result<(), HostError> {
    save(host, &last_key(session_id), answer).await
}

async fn load<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    key: &str,
) -> Result<Option<T>, HostError> {
    let req = KvGetReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    Ok(res
        .value
        .and_then(|value| serde_json::from_value::<T>(value).ok()))
}

async fn save<H: Host + ?Sized, T: Serialize>(
    host: &H,
    key: &str,
    value: &T,
) -> Result<(), HostError> {
    let req = KvPutReq {
        namespace: NAMESPACE.to_owned(),
        key: key.to_owned(),
        value: encode(value)?,
    };
    call_void(host, services::STORAGE, "kv_put", &req).await
}
