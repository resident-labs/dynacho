use std::collections::BTreeMap;

use dyna_session_contracts::SessionTreeNode;
use serde_json::Value;

use crate::host::HostError;
use crate::manifest::{
    FEED_DATA_LIMIT_BYTES, FEED_RATE_LIMIT_PER_MIN, FEED_RATE_WINDOW_MS, FEED_TEXT_LIMIT_BYTES,
    FIRE_PAYLOAD_LIMIT_BYTES, MAX_TIMER_DELAY_MS, MIN_EVERY_MS, MIN_TIMER_DELAY_MS,
    STATE_VALUE_LIMIT_BYTES,
};
use crate::models::{DigestEntry, IngestFeedReq, SubscriptionScope};
use crate::where_filter::parse_clauses;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Caller {
    Owner,
    Session(String),
}

pub(crate) struct TreeSnapshot {
    pub nodes: BTreeMap<String, SessionTreeNode>,
}

impl TreeSnapshot {
    pub(crate) fn is_open(&self, session_id: &str) -> bool {
        self.nodes.contains_key(session_id)
    }

    pub(crate) fn is_root(&self, session_id: &str) -> bool {
        self.nodes
            .get(session_id)
            .is_some_and(|node| node.parent_id.is_none())
    }

    pub(crate) fn parent(&self, session_id: &str) -> Option<&str> {
        self.nodes
            .get(session_id)
            .and_then(|node| node.parent_id.as_deref())
    }

    pub(crate) fn can_manage(&self, caller: &Caller, target: &str) -> bool {
        match caller {
            Caller::Owner => self.nodes.contains_key(target),
            Caller::Session(session) => self
                .nodes
                .get(target)
                .is_some_and(|node| node.ancestors.iter().any(|ancestor| ancestor == session)),
        }
    }
}

pub(crate) fn parse_duration_ms(raw: &str) -> Result<i64, HostError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(HostError::new("invalid_duration", "duration cannot be empty"));
    }
    let total_ms = parse_duration_parts(s)?;
    if total_ms < MIN_EVERY_MS {
        return Err(HostError::new(
            "invalid_duration",
            format!("every duration '{raw}' must be at least 1m"),
        ));
    }
    Ok(total_ms)
}

fn parse_duration_parts(s: &str) -> Result<i64, HostError> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut total: i64 = 0;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == start || i >= bytes.len() {
            return Err(HostError::new(
                "invalid_duration",
                format!("invalid duration '{s}'"),
            ));
        }
        let num: i64 = s[start..i]
            .parse()
            .map_err(|_| HostError::new("invalid_duration", format!("invalid duration '{s}'")))?;
        let unit_ms = match bytes[i] {
            b's' => 1_000i64,
            b'm' => 60_000i64,
            b'h' => 3_600_000i64,
            b'd' => 86_400_000i64,
            _ => {
                return Err(HostError::new(
                    "invalid_duration",
                    format!("unsupported unit in duration '{s}'"),
                ));
            }
        };
        i += 1;
        let part = num
            .checked_mul(unit_ms)
            .ok_or_else(|| HostError::new("invalid_duration", "duration overflow"))?;
        total = total
            .checked_add(part)
            .ok_or_else(|| HostError::new("invalid_duration", "duration overflow"))?;
    }
    Ok(total)
}

pub(crate) fn validate_subscription_shape(
    on: &[String],
    every: &str,
    where_clauses: &[String],
) -> Result<i64, HostError> {
    if on.is_empty() && every.trim().is_empty() {
        return Err(HostError::new(
            "invalid_subscription",
            "subscription must specify at least one of 'on' or 'every'",
        ));
    }
    for event_name in on {
        if event_name.trim().is_empty() {
            return Err(HostError::new(
                "invalid_subscription",
                "event name in 'on' cannot be empty",
            ));
        }
    }
    let every_ms = if every.trim().is_empty() {
        0
    } else {
        parse_duration_ms(every)?
    };
    let _ = parse_clauses(where_clauses)?;
    Ok(every_ms)
}

pub(crate) fn check_scope_authority(
    caller: &Caller,
    scope: SubscriptionScope,
    room_id: &str,
    session_id: &str,
    snapshot: &TreeSnapshot,
) -> Result<(), HostError> {
    match scope {
        SubscriptionScope::Machine => check_machine_scope(caller, room_id, session_id),
        SubscriptionScope::Room => check_room_scope(caller, room_id, session_id, snapshot),
        SubscriptionScope::Session => check_session_scope(caller, room_id, session_id, snapshot),
    }
}

fn check_machine_scope(
    caller: &Caller,
    room_id: &str,
    session_id: &str,
) -> Result<(), HostError> {
    if !matches!(caller, Caller::Owner) {
        return Err(HostError::new("forbidden", "machine scope is owner-only"));
    }
    if !room_id.is_empty() || !session_id.is_empty() {
        return Err(HostError::new(
            "invalid_argument",
            "machine scope requires empty room_id and session_id",
        ));
    }
    Ok(())
}

fn check_room_scope(
    caller: &Caller,
    room_id: &str,
    session_id: &str,
    snapshot: &TreeSnapshot,
) -> Result<(), HostError> {
    if room_id.is_empty() || !session_id.is_empty() {
        return Err(HostError::new(
            "invalid_argument",
            "room scope requires non-empty room_id and empty session_id",
        ));
    }
    match caller {
        Caller::Owner => Ok(()),
        Caller::Session(session) => {
            if snapshot.is_root(session) {
                Ok(())
            } else {
                Err(HostError::new(
                    "forbidden",
                    "room scope requires owner or room root session",
                ))
            }
        }
    }
}

fn check_session_scope(
    caller: &Caller,
    room_id: &str,
    session_id: &str,
    snapshot: &TreeSnapshot,
) -> Result<(), HostError> {
    if room_id.is_empty() || session_id.is_empty() {
        return Err(HostError::new(
            "invalid_argument",
            "session scope requires non-empty room_id and session_id",
        ));
    }
    match caller {
        Caller::Owner => Ok(()),
        Caller::Session(session) => {
            if session == session_id || snapshot.can_manage(caller, session_id) {
                Ok(())
            } else {
                Err(HostError::new(
                    "forbidden",
                    "session scope requires owner, self, or managing ancestor",
                ))
            }
        }
    }
}

pub(crate) fn check_delivery_target(
    caller: &Caller,
    wake: &str,
    deliver_service: Option<&str>,
    snapshot: &TreeSnapshot,
) -> Result<(), HostError> {
    let has_wake = !wake.trim().is_empty();
    let has_service = deliver_service.is_some_and(|s| !s.trim().is_empty());
    if has_wake == has_service {
        return Err(HostError::new(
            "invalid_argument",
            "exactly one of 'wake' or 'deliver_service' must be set",
        ));
    }
    if has_wake {
        check_wake_target(caller, wake, snapshot)
    } else {
        Ok(())
    }
}

pub(crate) fn check_wake_target(
    caller: &Caller,
    wake: &str,
    snapshot: &TreeSnapshot,
) -> Result<(), HostError> {
    if wake.trim().is_empty() {
        return Err(HostError::new("invalid_argument", "wake target is required"));
    }
    if !snapshot.is_open(wake) {
        return Err(HostError::new(
            "invalid_argument",
            format!("wake target '{wake}' is not an open session in scope"),
        ));
    }
    match caller {
        Caller::Owner => Ok(()),
        Caller::Session(session) => {
            let allowed = wake == session
                || snapshot.is_root(session)
                || snapshot.parent(session) == Some(wake)
                || snapshot.can_manage(caller, wake);
            if allowed {
                Ok(())
            } else {
                Err(HostError::new(
                    "forbidden",
                    format!("session '{session}' cannot wake '{wake}'"),
                ))
            }
        }
    }
}

pub(crate) fn compute_missed_catchup(due_at_ms: i64, every_ms: i64, now_ms: i64) -> (u64, i64, i64) {
    let late_by_ms = now_ms.saturating_sub(due_at_ms).max(0);
    let slots = (late_by_ms / every_ms).saturating_add(1);
    let next_due_at_ms = due_at_ms.saturating_add(slots.saturating_mul(every_ms));
    let missed_slots = u64::try_from(slots).unwrap_or(u64::MAX);
    (missed_slots, late_by_ms, next_due_at_ms)
}

pub(crate) fn compute_coalesced_delay_ms(earliest_wake_at_ms: i64, now_ms: i64) -> u64 {
    let delta = earliest_wake_at_ms.saturating_sub(now_ms).max(0);
    let raw = u64::try_from(delta).unwrap_or(MAX_TIMER_DELAY_MS);
    raw.clamp(MIN_TIMER_DELAY_MS, MAX_TIMER_DELAY_MS)
}

pub(crate) fn format_late_suffix(late_by_ms: i64, missed_slots: u64) -> String {
    if late_by_ms <= 0 {
        return String::new();
    }
    if late_by_ms >= 1_000 {
        let secs = late_by_ms / 1_000;
        format!(" (recovered after restart: late by {secs}s, {missed_slots} missed slot(s))")
    } else {
        format!(" (recovered after restart: late by {late_by_ms}ms, {missed_slots} missed slot(s))")
    }
}

pub(crate) fn format_due_notice(
    sub_id: &str,
    every: &str,
    late_by_ms: i64,
    missed_slots: u64,
) -> String {
    let suffix = format_late_suffix(late_by_ms, missed_slots);
    format!("subscription {sub_id} fired (hook.due, every {every}){suffix}")
}

pub(crate) fn format_digest_notice(
    sub_id: &str,
    entries: &[DigestEntry],
    late_by_ms: i64,
    missed_slots: u64,
) -> String {
    let suffix = format_late_suffix(late_by_ms, missed_slots);
    let lines: Vec<String> = entries
        .iter()
        .map(|e| format!("- [{}] {}", e.event_type, e.summary))
        .collect();
    format!(
        "subscription {sub_id} fired (hook.digest, {} event(s)){suffix}\n{}",
        entries.len(),
        lines.join("\n")
    )
}

pub(crate) fn format_event_notice(sub_id: &str, event_type: &str, summary: &str) -> String {
    if summary.is_empty() {
        format!("subscription {sub_id} fired ({event_type})")
    } else {
        format!("subscription {sub_id} fired ({event_type}): {summary}")
    }
}

pub(crate) fn format_manual_fire_notice(sub_id: &str, kind: &str, payload: Option<&Value>) -> String {
    match payload {
        Some(val) => format!("subscription {sub_id} fired ({kind}): {val}"),
        None => format!("subscription {sub_id} fired ({kind})"),
    }
}

pub(crate) fn validate_state_value(val: &Value) -> Result<(), HostError> {
    let encoded =
        serde_json::to_vec(val).map_err(|err| HostError::new("invalid_json", err.to_string()))?;
    if encoded.len() > STATE_VALUE_LIMIT_BYTES {
        return Err(HostError::new(
            "payload_too_large",
            format!("state value exceeds {STATE_VALUE_LIMIT_BYTES} bytes"),
        ));
    }
    Ok(())
}

pub(crate) fn validate_fire_payload(
    event: Option<&Value>,
    data: Option<&Value>,
) -> Result<(&'static str, Option<Value>), HostError> {
    if event.is_some() && data.is_some() {
        return Err(HostError::new(
            "invalid_argument",
            "fire accepts either 'event' or 'data', not both",
        ));
    }
    if let Some(val) = event {
        check_fire_size(val)?;
        return Ok(("hook.event", Some(val.clone())));
    }
    if let Some(val) = data {
        check_fire_size(val)?;
        return Ok(("hook.fired", Some(val.clone())));
    }
    Ok(("hook.due", None))
}

fn check_fire_size(val: &Value) -> Result<(), HostError> {
    let encoded =
        serde_json::to_vec(val).map_err(|err| HostError::new("invalid_json", err.to_string()))?;
    if encoded.len() > FIRE_PAYLOAD_LIMIT_BYTES {
        return Err(HostError::new(
            "payload_too_large",
            format!("fire payload exceeds {FIRE_PAYLOAD_LIMIT_BYTES} bytes"),
        ));
    }
    Ok(())
}

pub(crate) fn validate_feed_input(req: &IngestFeedReq) -> Result<(), HostError> {
    if req.room_id.trim().is_empty()
        || req.service.trim().is_empty()
        || req.msg_id.trim().is_empty()
        || req.author.trim().is_empty()
    {
        return Err(HostError::new(
            "invalid_argument",
            "room_id, service, msg_id, and author are required",
        ));
    }
    if has_control_chars(&req.msg_id) || has_control_chars(&req.author) {
        return Err(HostError::new(
            "invalid_argument",
            "msg_id and author must not contain control characters",
        ));
    }
    if req.text.len() > FEED_TEXT_LIMIT_BYTES {
        return Err(HostError::new(
            "payload_too_large",
            format!("feed text exceeds {FEED_TEXT_LIMIT_BYTES} bytes"),
        ));
    }
    if let Some(data) = &req.data {
        let encoded = serde_json::to_vec(data)
            .map_err(|err| HostError::new("invalid_json", err.to_string()))?;
        if encoded.len() > FEED_DATA_LIMIT_BYTES {
            return Err(HostError::new(
                "payload_too_large",
                format!("feed data exceeds {FEED_DATA_LIMIT_BYTES} bytes"),
            ));
        }
    }
    Ok(())
}

fn has_control_chars(s: &str) -> bool {
    s.chars().any(char::is_control)
}

pub(crate) fn prune_and_check_rate(timestamps: &mut Vec<i64>, now_ms: i64) -> Result<(), HostError> {
    let cutoff = now_ms.saturating_sub(FEED_RATE_WINDOW_MS);
    timestamps.retain(|ts| *ts > cutoff);
    if timestamps.len() >= FEED_RATE_LIMIT_PER_MIN {
        return Err(HostError::new(
            "rate_limited",
            format!("service feed rate limit exceeded ({FEED_RATE_LIMIT_PER_MIN}/min)"),
        ));
    }
    timestamps.push(now_ms);
    Ok(())
}
