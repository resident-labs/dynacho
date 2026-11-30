use nacho_contracts::services;
use nacho_contracts::storage::{KvGetReq, KvGetRes, KvListReq, KvListRes, KvPutReq};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::host::{Host, HostError, call_json, decode, encode};
use crate::models::{GoalJournal, RoomGoals};

pub(crate) const NS_ROOM: &str = "dyna_goals_room";
pub(crate) const NS_JOURNAL: &str = "dyna_goals_journal";
const ROOM_PREFIX: &str = "room:";

pub(crate) fn room_key(room_id: &str) -> String {
    format!("{ROOM_PREFIX}{room_id}")
}

pub(crate) fn journal_key(room_id: &str, goal_id: &str) -> String {
    format!("journal:{room_id}:{goal_id}")
}

async fn get_kv<H: Host + ?Sized, T: DeserializeOwned>(
    host: &H,
    namespace: &str,
    key: &str,
) -> Result<Option<T>, HostError> {
    let req = KvGetReq {
        namespace: namespace.to_owned(),
        key: key.to_owned(),
    };
    let res: KvGetRes = call_json(host, services::STORAGE, "kv_get", &req).await?;
    res.value.map(decode).transpose()
}

async fn put_kv<H: Host + ?Sized, T: Serialize>(
    host: &H,
    namespace: &str,
    key: String,
    value: &T,
) -> Result<(), HostError> {
    let req = KvPutReq {
        namespace: namespace.to_owned(),
        key,
        value: encode(value)?,
    };
    call_json::<_, _, Value>(host, services::STORAGE, "kv_put", &req).await?;
    Ok(())
}

pub(crate) async fn get_room_goals<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
) -> Result<RoomGoals, HostError> {
    Ok(get_kv(host, NS_ROOM, &room_key(room_id))
        .await?
        .unwrap_or_default())
}

pub(crate) async fn put_room_goals<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    room: &RoomGoals,
) -> Result<(), HostError> {
    put_kv(host, NS_ROOM, room_key(room_id), room).await
}

pub(crate) async fn list_room_goals<H: Host + ?Sized>(
    host: &H,
) -> Result<Vec<(String, RoomGoals)>, HostError> {
    let req = KvListReq {
        namespace: NS_ROOM.to_owned(),
        prefix: ROOM_PREFIX.to_owned(),
    };
    let res: KvListRes = call_json(host, services::STORAGE, "kv_list", &req).await?;
    let mut rooms = Vec::new();
    for entry in res.entries {
        let room_id = entry.key.trim_start_matches(ROOM_PREFIX).to_owned();
        rooms.push((room_id, decode(entry.value)?));
    }
    Ok(rooms)
}

pub(crate) async fn get_journal<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    goal_id: &str,
) -> Result<GoalJournal, HostError> {
    Ok(get_kv(host, NS_JOURNAL, &journal_key(room_id, goal_id))
        .await?
        .unwrap_or_default())
}

pub(crate) async fn put_journal<H: Host + ?Sized>(
    host: &H,
    room_id: &str,
    goal_id: &str,
    journal: &GoalJournal,
) -> Result<(), HostError> {
    put_kv(host, NS_JOURNAL, journal_key(room_id, goal_id), journal).await
}
