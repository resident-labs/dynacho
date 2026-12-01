use std::collections::BTreeMap;

use nacho_contracts::services;
use nacho_contracts::storage::{KvDeleteReq, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use serde_json::Value;

use crate::host::{Host, HostError, call_json, encode};
use crate::models::{CheckinState, HoldRecord};

pub(crate) const NS_HOLDS: &str = "dyna_resp_holds";
pub(crate) const NS_CHECKINS_SESS: &str = "dyna_checkins_sess";
const HOLD_PREFIX: &str = "hold:";

fn hold_key(kind: &str, id: &str) -> String {
    format!("{HOLD_PREFIX}{kind}:{id}")
}

pub(crate) async fn get_hold<H: Host + ?Sized>(
    host: &H,
    kind: &str,
    id: &str,
) -> Result<Option<HoldRecord>, HostError> {
    let req = KvGetReq {
        namespace: NS_HOLDS.to_owned(),
        key: hold_key(kind, id),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    res.value
        .map(|value| {
            serde_json::from_value(value)
                .map_err(|err| HostError::new("storage_decode", err.to_string()))
        })
        .transpose()
}

pub(crate) async fn put_hold<H: Host + ?Sized>(
    host: &H,
    hold: &HoldRecord,
) -> Result<(), HostError> {
    let req = KvPutReq {
        namespace: NS_HOLDS.to_owned(),
        key: hold_key(&hold.kind, &hold.id),
        value: encode(hold)?,
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_put", &req).await?;
    Ok(())
}

pub(crate) async fn delete_hold<H: Host + ?Sized>(
    host: &H,
    kind: &str,
    id: &str,
) -> Result<(), HostError> {
    let req = KvDeleteReq {
        namespace: NS_HOLDS.to_owned(),
        key: hold_key(kind, id),
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_delete", &req).await?;
    Ok(())
}

pub(crate) async fn list_session_holds<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<Vec<HoldRecord>, HostError> {
    let req = KvListReq {
        namespace: NS_HOLDS.to_owned(),
        prefix: HOLD_PREFIX.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    let mut holds = Vec::new();
    for entry in res.entries {
        match serde_json::from_value::<HoldRecord>(entry.value) {
            Ok(hold) if hold.session_id == session_id => holds.push(hold),
            Ok(_) => {}
            Err(err) => host.log(
                "warn",
                &format!("skipping undecodable hold record {}: {err}", entry.key),
            ),
        }
    }
    Ok(holds)
}

fn checkin_sess_key(session_id: &str) -> String {
    format!("sess:{session_id}")
}

pub(crate) async fn get_checkin_state<H: Host + ?Sized>(
    host: &H,
    session_id: &str,
) -> Result<CheckinState, HostError> {
    let req = KvGetReq {
        namespace: NS_CHECKINS_SESS.to_owned(),
        key: checkin_sess_key(session_id),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    match res.value {
        Some(value) => serde_json::from_value(value)
            .map_err(|err| HostError::new("storage_decode", err.to_string())),
        None => Ok(CheckinState::default()),
    }
}

pub(crate) async fn save_checkin_states<H: Host + ?Sized>(
    host: &H,
    updates: &BTreeMap<String, CheckinState>,
) -> Result<(), HostError> {
    for (session_id, next_state) in updates {
        let req = KvPutReq {
            namespace: NS_CHECKINS_SESS.to_owned(),
            key: checkin_sess_key(session_id),
            value: encode(next_state)?,
        };
        call_json::<_, _, Value>(host, services::STORAGE, "kv_put", &req).await?;
    }
    Ok(())
}
