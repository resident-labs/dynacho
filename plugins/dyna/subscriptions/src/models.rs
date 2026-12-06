use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionScope {
    Machine,
    Room,
    Session,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubStatus {
    #[default]
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionRecord {
    pub id: String,
    pub scope: SubscriptionScope,
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub on: Vec<String>,
    #[serde(default)]
    pub every: String,
    #[serde(default)]
    pub every_ms: i64,
    #[serde(rename = "where", default)]
    pub where_clauses: Vec<String>,
    #[serde(default)]
    pub wake: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deliver_service: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub deliver_owner: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub parent: String,
    #[serde(default)]
    pub latest: bool,
    #[serde(default)]
    pub status: SubStatus,
    #[serde(rename = "default", default)]
    pub is_default: bool,
    #[serde(default)]
    pub due_at_ms: i64,
    #[serde(default)]
    pub last_at_ms: i64,
    #[serde(default)]
    pub missed_fires: u64,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
}

impl SubscriptionRecord {
    pub(crate) fn is_enabled(&self) -> bool {
        self.status == SubStatus::Enabled
    }

    pub(crate) fn digest_route_changed(&self, other: &Self) -> bool {
        self.on != other.on
            || self.where_clauses != other.where_clauses
            || self.wake != other.wake
            || self.deliver_service != other.deliver_service
            || self.deliver_owner != other.deliver_owner
    }

    pub(crate) fn to_info(&self, waiting: usize) -> SubscriptionInfo {
        SubscriptionInfo {
            id: self.id.clone(),
            scope: self.scope,
            room_id: self.room_id.clone(),
            session_id: self.session_id.clone(),
            on: self.on.clone(),
            every: self.every.clone(),
            every_ms: self.every_ms,
            where_clauses: self.where_clauses.clone(),
            wake: self.wake.clone(),
            deliver_service: self.deliver_service.clone(),
            deliver_owner: self.deliver_owner.clone(),
            key: self.key.clone(),
            parent: self.parent.clone(),
            latest: self.latest,
            disabled: !self.is_enabled(),
            next_at_ms: self.due_at_ms,
            last_at_ms: self.last_at_ms,
            waiting,
            missed_fires: self.missed_fires,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionInfo {
    pub id: String,
    pub scope: SubscriptionScope,
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub on: Vec<String>,
    #[serde(default)]
    pub every: String,
    #[serde(default)]
    pub every_ms: i64,
    #[serde(rename = "where", default)]
    pub where_clauses: Vec<String>,
    #[serde(default)]
    pub wake: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deliver_service: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub deliver_owner: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub parent: String,
    #[serde(default)]
    pub latest: bool,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub next_at_ms: i64,
    #[serde(default)]
    pub last_at_ms: i64,
    #[serde(default)]
    pub waiting: usize,
    #[serde(default)]
    pub missed_fires: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventFields {
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub number: Option<u64>,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub actor: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub service: String,
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DigestEntry {
    pub event_type: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default)]
    pub received_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_wake: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_deliver_service: Option<String>,
}

impl DigestEntry {
    pub(crate) fn matches_target(&self, sub: &SubscriptionRecord) -> bool {
        if let Some(wake) = self.pinned_wake.as_deref()
            && sub.wake != wake
        {
            return false;
        }
        if let Some(svc) = self.pinned_deliver_service.as_deref()
            && sub.deliver_service.as_deref() != Some(svc)
        {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DigestBuffer {
    #[serde(default)]
    pub entries: Vec<DigestEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct KeyState {
    #[serde(default)]
    pub values: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubIndex {
    #[serde(default)]
    pub next_seq: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedDedupRecord {
    #[serde(default)]
    pub seen_at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedRateWindow {
    #[serde(default)]
    pub timestamps_ms: Vec<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AddReq {
    pub scope: SubscriptionScope,
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub actor_session: Option<String>,
    #[serde(default)]
    pub on: Vec<String>,
    #[serde(default)]
    pub every: String,
    #[serde(rename = "where", default)]
    pub where_clauses: Vec<String>,
    #[serde(default)]
    pub wake: String,
    #[serde(default)]
    pub deliver_service: Option<String>,
    #[serde(default)]
    pub deliver_owner: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub parent: String,
    #[serde(default)]
    pub latest: bool,
    #[serde(rename = "default", default)]
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddRes {
    pub subscription: SubscriptionInfo,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpdateReq {
    pub id: String,
    #[serde(default)]
    pub actor_session: Option<String>,
    #[serde(default)]
    pub on: Option<Vec<String>>,
    #[serde(default)]
    pub every: Option<String>,
    #[serde(rename = "where", default)]
    pub where_clauses: Option<Vec<String>>,
    #[serde(default)]
    pub wake: Option<String>,
    #[serde(default)]
    pub deliver_service: Option<String>,
    #[serde(default)]
    pub deliver_owner: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub latest: Option<bool>,
    #[serde(default)]
    pub parent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateRes {
    pub subscription: SubscriptionInfo,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FireReq {
    pub id: String,
    #[serde(default)]
    pub actor_session: Option<String>,
    #[serde(default)]
    pub event: Option<Value>,
    #[serde(default)]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FireRes {
    pub subscription_id: String,
    pub kind: String,
    pub wake: String,
    pub fired_at_ms: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SetEnabledReq {
    pub id: String,
    pub enabled: bool,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetEnabledRes {
    pub subscription: SubscriptionInfo,
}

fn deserialize_double_option<'de, D>(deserializer: D) -> Result<Option<Option<Value>>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Value::deserialize(deserializer)?;
    if val.is_null() {
        Ok(Some(None))
    } else {
        Ok(Some(Some(val)))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct StateReq {
    pub id: String,
    #[serde(default)]
    pub actor_session: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub value: Option<Option<Value>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateRes {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<BTreeMap<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ListReq {
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub scope: Option<SubscriptionScope>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRes {
    pub subscriptions: Vec<SubscriptionInfo>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RemoveReq {
    pub id: String,
    #[serde(default)]
    pub actor_session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveRes {
    pub id: String,
    pub removed: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IngestFeedReq {
    pub room_id: String,
    pub service: String,
    pub msg_id: String,
    pub author: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestFeedRes {
    pub duplicate: bool,
    pub matched: usize,
    pub fired: usize,
    pub buffered: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeliverEventReq {
    pub room_id: String,
    pub event_type: String,
    #[serde(default)]
    pub fields: Vec<EventFields>,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverEventRes {
    pub matched: usize,
    pub fired: usize,
    pub buffered: usize,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TickReq {
    #[serde(default)]
    pub now_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickRes {
    pub fired: usize,
    pub deferred: usize,
    pub next_delay_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SessionClosedEvent {
    pub room_id: String,
    #[serde(default)]
    pub closed: Vec<String>,
}
