use nacho_contracts::services;
use nacho_contracts::storage::{
    KvDeleteReq, KvEntry, KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::crypto::{constant_time_eq_str, sha256_hex};
use crate::host::{Host, HostError, call_json, encode};
use crate::manifest::SWEEP_INTERVAL_MS;
use crate::models::{
    ConnectError, ConnectSession, ConnectSettings, LinkAttempt, LinkRecord, NonceEntry,
    PendingApproval, SESSION_ABSOLUTE_SECS, TrustedDevice, matches_device_jkt,
};

pub const NS_CONNECT: &str = "dyna_connect";
pub const KEY_LINK: &str = "connect/link";
pub const KEY_ATTEMPT: &str = "connect/attempt";
pub const KEY_SETTINGS: &str = "connect/settings";
pub const PREFIX_SESSIONS: &str = "connect/sessions/";
pub const PREFIX_DEVICES: &str = "connect/devices/";
pub const PREFIX_PENDING_APPROVALS: &str = "connect/pending_approvals/";
pub const PREFIX_NONCES: &str = "connect/nonces/";
const PREFIX_REVOKED: &str = "connect/revoked/";
const REVOKED_RETENTION_SECS: i64 = SESSION_ABSOLUTE_SECS + (SWEEP_INTERVAL_MS / 1_000) as i64;

pub fn session_key(id: &str) -> String {
    format!("{PREFIX_SESSIONS}{id}")
}

pub fn device_key(jkt: &str) -> String {
    format!("{PREFIX_DEVICES}{jkt}")
}

pub fn pending_approval_key(jkt: &str) -> String {
    format!("{PREFIX_PENDING_APPROVALS}{jkt}")
}

pub fn nonce_key(material: &str) -> String {
    format!("{PREFIX_NONCES}{}", sha256_hex(material.as_bytes()))
}

fn storage_err(err: HostError) -> ConnectError {
    ConnectError::Storage(err.to_string())
}

async fn get_kv<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    key: &str,
) -> Result<Option<T>, ConnectError> {
    let req = KvGetReq {
        namespace: NS_CONNECT.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req)
        .await
        .map_err(storage_err)?;
    res.value
        .map(|val| serde_json::from_value(val).map_err(|err| ConnectError::Storage(err.to_string())))
        .transpose()
}

async fn list_kv<H: Host + ?Sized>(host: &H, prefix: &str) -> Result<Vec<KvEntry>, ConnectError> {
    let req = KvListReq {
        namespace: NS_CONNECT.to_owned(),
        prefix: prefix.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req)
        .await
        .map_err(storage_err)?;
    Ok(res.entries)
}

async fn put_kv<H: Host + ?Sized, T: Serialize>(
    host: &H,
    key: &str,
    value: &T,
) -> Result<(), ConnectError> {
    let req = KvPutReq {
        namespace: NS_CONNECT.to_owned(),
        key: key.to_owned(),
        value: encode(value).map_err(storage_err)?,
    };
    let _: Value = call_json(host, services::STORAGE, "kv_put", &req)
        .await
        .map_err(storage_err)?;
    Ok(())
}

async fn delete_kv<H: Host + ?Sized>(host: &H, key: &str) -> Result<(), ConnectError> {
    let req = KvDeleteReq {
        namespace: NS_CONNECT.to_owned(),
        key: key.to_owned(),
    };
    let _: Value = call_json(host, services::STORAGE, "kv_delete", &req)
        .await
        .map_err(storage_err)?;
    Ok(())
}

pub async fn get_link<H: Host + ?Sized>(host: &H) -> Result<Option<LinkRecord>, ConnectError> {
    get_kv(host, KEY_LINK).await
}

pub async fn put_link<H: Host + ?Sized>(host: &H, link: &LinkRecord) -> Result<(), ConnectError> {
    put_kv(host, KEY_LINK, link).await?;
    host.session_state_changed();
    Ok(())
}

pub async fn delete_link<H: Host + ?Sized>(host: &H) -> Result<(), ConnectError> {
    delete_kv(host, KEY_LINK).await?;
    host.session_state_changed();
    Ok(())
}

pub async fn get_attempt<H: Host + ?Sized>(host: &H) -> Result<LinkAttempt, ConnectError> {
    Ok(get_kv(host, KEY_ATTEMPT).await?.unwrap_or_default())
}

pub async fn put_attempt<H: Host + ?Sized>(
    host: &H,
    attempt: &LinkAttempt,
) -> Result<(), ConnectError> {
    put_kv(host, KEY_ATTEMPT, attempt).await
}

pub async fn get_settings<H: Host + ?Sized>(host: &H) -> Result<ConnectSettings, ConnectError> {
    Ok(get_kv(host, KEY_SETTINGS).await?.unwrap_or_default())
}

pub async fn put_settings<H: Host + ?Sized>(
    host: &H,
    settings: &ConnectSettings,
) -> Result<(), ConnectError> {
    put_kv(host, KEY_SETTINGS, settings).await
}

pub async fn get_session<H: Host + ?Sized>(
    host: &H,
    id: &str,
) -> Result<Option<ConnectSession>, ConnectError> {
    get_kv(host, &session_key(id)).await
}

pub async fn put_session<H: Host + ?Sized>(
    host: &H,
    session: &ConnectSession,
) -> Result<(), ConnectError> {
    put_kv(host, &session_key(&session.id), session).await
}

async fn delete_session<H: Host + ?Sized>(host: &H, id: &str) -> Result<(), ConnectError> {
    delete_kv(host, &session_key(id)).await
}

fn revoked_key(id: &str) -> String {
    format!("{PREFIX_REVOKED}{id}")
}

pub(crate) async fn is_session_revoked<H: Host + ?Sized>(
    host: &H,
    id: &str,
) -> Result<bool, ConnectError> {
    Ok(get_kv::<H, i64>(host, &revoked_key(id)).await?.is_some())
}

pub(crate) async fn revoke_session<H: Host + ?Sized>(
    host: &H,
    id: &str,
) -> Result<(), ConnectError> {
    put_kv(host, &revoked_key(id), &host.now_secs()).await?;
    host.session_state_changed();
    let _ = delete_session(host, id).await;
    Ok(())
}

pub async fn list_sessions<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<ConnectSession>, ConnectError> {
    let entries = list_kv(host, PREFIX_SESSIONS).await?;
    let mut sessions = Vec::new();
    for entry in entries {
        if let Ok(session) = serde_json::from_value::<ConnectSession>(entry.value) {
            sessions.push(session);
        }
    }
    sessions.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
    Ok(sessions)
}

pub async fn find_session_by_token_hash<H: Host + ?Sized>(
    host: &H,
    token_hash: &str,
    now_secs: i64,
) -> Result<Option<ConnectSession>, ConnectError> {
    let sessions = list_sessions(host).await?;
    for session in sessions {
        if constant_time_eq_str(&session.token_hash, token_hash) {
            return Ok(Some(session));
        }
        if session
            .prev_token_hash
            .as_deref()
            .is_some_and(|prev| constant_time_eq_str(prev, token_hash))
            && session
                .prev_valid_until
                .is_some_and(|until| now_secs < until)
        {
            return Ok(Some(session));
        }
    }
    Ok(None)
}

pub async fn get_device<H: Host + ?Sized>(
    host: &H,
    jkt: &str,
) -> Result<Option<TrustedDevice>, ConnectError> {
    get_kv(host, &device_key(jkt)).await
}

pub async fn put_device<H: Host + ?Sized>(
    host: &H,
    device: &TrustedDevice,
) -> Result<(), ConnectError> {
    put_kv(host, &device_key(&device.jkt), device).await
}

pub async fn delete_device<H: Host + ?Sized>(host: &H, jkt: &str) -> Result<(), ConnectError> {
    delete_kv(host, &device_key(jkt)).await
}

pub async fn list_devices<H: Host + ?Sized>(host: &H) -> Result<Vec<TrustedDevice>, ConnectError> {
    let entries = list_kv(host, PREFIX_DEVICES).await?;
    let mut devices = Vec::new();
    for entry in entries {
        if let Ok(device) = serde_json::from_value::<TrustedDevice>(entry.value) {
            devices.push(device);
        }
    }
    devices.sort_by(|a, b| a.trusted_at.cmp(&b.trusted_at).then_with(|| a.jkt.cmp(&b.jkt)));
    Ok(devices)
}

pub async fn get_pending_approval<H: Host + ?Sized>(
    host: &H,
    jkt: &str,
) -> Result<Option<PendingApproval>, ConnectError> {
    get_kv(host, &pending_approval_key(jkt)).await
}

pub async fn put_pending_approval<H: Host + ?Sized>(
    host: &H,
    approval: &PendingApproval,
) -> Result<(), ConnectError> {
    put_kv(host, &pending_approval_key(&approval.jkt), approval).await
}

pub async fn delete_pending_approval<H: Host + ?Sized>(
    host: &H,
    jkt: &str,
) -> Result<(), ConnectError> {
    delete_kv(host, &pending_approval_key(jkt)).await
}

pub async fn list_pending_approvals<H: Host + ?Sized>(
    host: &H,
    now_secs: i64,
) -> Result<Vec<PendingApproval>, ConnectError> {
    let entries = list_kv(host, PREFIX_PENDING_APPROVALS).await?;
    let mut approvals = Vec::new();
    for entry in entries {
        if let Ok(approval) = serde_json::from_value::<PendingApproval>(entry.value)
            && approval.expires_at > now_secs
        {
            approvals.push(approval);
        }
    }
    approvals.sort_by(|a, b| a.expires_at.cmp(&b.expires_at).then_with(|| a.jkt.cmp(&b.jkt)));
    Ok(approvals)
}

pub async fn consume_nonce<H: Host + ?Sized>(
    host: &H,
    material: &str,
    now_secs: i64,
    expires_at: i64,
) -> Result<(), ConnectError> {
    prune_expired_nonces(host, now_secs).await?;
    let key = nonce_key(material);
    if let Some(existing) = get_kv::<H, NonceEntry>(host, &key).await?
        && existing.expires_at > now_secs
    {
        return Err(ConnectError::http(403, "replayed_nonce", "replayed nonce"));
    }
    put_kv(host, &key, &NonceEntry { expires_at }).await
}

pub async fn prune_expired_nonces<H: Host + ?Sized>(
    host: &H,
    now_secs: i64,
) -> Result<(), ConnectError> {
    let entries = list_kv(host, PREFIX_NONCES).await?;
    for entry in entries {
        if let Ok(nonce) = serde_json::from_value::<NonceEntry>(entry.value)
            && nonce.expires_at <= now_secs
        {
            let _ = delete_kv(host, &entry.key).await;
        }
    }
    Ok(())
}

pub async fn prune_expired<H: Host + ?Sized>(host: &H, now_secs: i64) -> Result<(), ConnectError> {
    prune_expired_nonces(host, now_secs).await?;
    for entry in list_kv(host, PREFIX_PENDING_APPROVALS).await? {
        if let Ok(approval) = serde_json::from_value::<PendingApproval>(entry.value)
            && approval.expires_at <= now_secs
        {
            let _ = delete_kv(host, &entry.key).await;
        }
    }
    let mut removed_sessions = false;
    for entry in list_kv(host, PREFIX_SESSIONS).await? {
        if let Ok(session) = serde_json::from_value::<ConnectSession>(entry.value)
            && (session.end <= now_secs
                || is_session_revoked(host, &session.id).await.unwrap_or(false))
            && delete_kv(host, &entry.key).await.is_ok()
        {
            removed_sessions = true;
        }
    }
    if removed_sessions {
        host.session_state_changed();
    }
    prune_tombstones(host, now_secs).await
}

async fn prune_tombstones<H: Host + ?Sized>(host: &H, now_secs: i64) -> Result<(), ConnectError> {
    for entry in list_kv(host, PREFIX_REVOKED).await? {
        if let Some(id) = entry.key.strip_prefix(PREFIX_REVOKED)
            && let Some(revoked_at) = entry.value.as_i64()
            && now_secs >= revoked_at.saturating_add(REVOKED_RETENTION_SECS)
            && delete_session(host, id).await.is_ok()
        {
            let _ = delete_kv(host, &entry.key).await;
        }
    }
    Ok(())
}

pub async fn advance_epoch<H: Host + ?Sized>(
    host: &H,
    new_epoch: i64,
    generation: i64,
) -> Result<Option<LinkRecord>, ConnectError> {
    let Some(mut link) = get_link(host).await? else {
        return Ok(None);
    };
    if !link.linked || link.generation != generation {
        return Ok(None);
    }
    if new_epoch > link.epoch {
        link.epoch = new_epoch;
        put_link(host, &link).await?;
    }
    Ok(Some(link))
}

pub async fn revoke_sessions_for_relay_device<H: Host + ?Sized>(
    host: &H,
    relay_device: &str,
) -> Result<(), ConnectError> {
    for session in list_sessions(host).await? {
        if session.relay_device == relay_device {
            revoke_session(host, &session.id).await?;
        }
    }
    for entry in list_kv(host, PREFIX_PENDING_APPROVALS).await? {
        if let Ok(approval) = serde_json::from_value::<PendingApproval>(entry.value)
            && approval.relay_device == relay_device
        {
            delete_kv(host, &entry.key).await?;
        }
    }
    Ok(())
}

pub async fn revoke_sessions_for_jkt<H: Host + ?Sized>(
    host: &H,
    jkt: &str,
) -> Result<(), ConnectError> {
    for session in list_sessions(host).await? {
        if matches_device_jkt(jkt, &session.jkt, session.trusted_jkt.as_deref()) {
            revoke_session(host, &session.id).await?;
        }
    }
    delete_pending_approval(host, jkt).await?;
    Ok(())
}

pub async fn clear_link_data<H: Host + ?Sized>(host: &H) -> Result<(), ConnectError> {
    delete_link(host).await?;
    for entry in list_kv(host, PREFIX_SESSIONS).await? {
        if let Some(id) = entry.key.strip_prefix(PREFIX_SESSIONS) {
            revoke_session(host, id).await?;
        }
    }
    for prefix in [PREFIX_PENDING_APPROVALS, PREFIX_NONCES] {
        for entry in list_kv(host, prefix).await? {
            delete_kv(host, &entry.key).await?;
        }
    }
    Ok(())
}
