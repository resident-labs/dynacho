use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use dyna_room::tree::Tree;
use dyna_room::types::Principal;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::host::HostError;
use crate::models::{
    CLIENT_ID_LIMIT, DEFAULT_EXPIRES_IN_MS, OpBucket, OpClass, OpResult, OpState, Operation,
    QUESTION_ANSWERED_LIST_LIMIT, QUESTION_TEXT_LIMIT, QuestionRecord, QuestionState,
};

pub(crate) struct RoomTreeSnapshot {
    pub tree: Tree,
    pub inactive: BTreeSet<String>,
    pub names: BTreeMap<String, String>,
}

impl RoomTreeSnapshot {
    pub(crate) fn is_root(&self, session_id: &str) -> bool {
        self.tree.root() == Some(session_id)
    }

    pub(crate) fn label(&self, session_id: &str) -> String {
        self.names
            .get(session_id)
            .filter(|name| !name.is_empty())
            .map_or_else(|| session_id.to_owned(), Clone::clone)
    }

    pub(crate) fn is_open(&self, session_id: &str) -> bool {
        self.tree.contains(session_id) && !self.inactive.contains(session_id)
    }
}

pub(crate) fn resolve_submit_actor(
    actor: Option<Principal>,
    actor_session: Option<&str>,
) -> Result<Principal, HostError> {
    let candidate = match actor {
        Some(p) => p,
        None => match actor_session.map(str::trim).filter(|s| !s.is_empty()) {
            Some(sid) => Principal::session(sid),
            None => Principal::Owner,
        },
    };
    if let Principal::Session { session } = &candidate
        && session.trim().is_empty()
    {
        return Err(HostError::new("invalid_input", "actor session cannot be empty"));
    }
    Ok(candidate)
}

pub(crate) fn resolve_action_actor(actor_session: Option<&str>) -> Principal {
    match actor_session.map(str::trim).filter(|s| !s.is_empty()) {
        Some(sid) => Principal::session(sid),
        None => Principal::Owner,
    }
}

pub(crate) fn request_scope<'a>(
    actor: &'a Principal,
    plugin_id: &'a str,
) -> (&'static str, &'a str) {
    match actor {
        Principal::Owner => ("owner", plugin_id),
        Principal::Session { session } => ("session", session.as_str()),
        Principal::Engine => ("engine", plugin_id),
        Principal::Service { name } => ("service", name.as_str()),
    }
}

pub(crate) fn canonical_json_sha256(value: &Value) -> String {
    let canonical = canonicalize_value(value);
    let bytes = serde_json::to_vec(&canonical).unwrap_or_default();
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn canonicalize_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&str, Value> = map
                .iter()
                .map(|(k, v)| (k.as_str(), canonicalize_value(v)))
                .collect();
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.to_owned(), v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_value).collect()),
        other => other.clone(),
    }
}

pub(crate) fn compute_expires_at(now_ms: i64, expires_in_ms: Option<i64>) -> Result<i64, HostError> {
    let ttl = match expires_in_ms {
        Some(ms) if ms < 0 => {
            return Err(HostError::new("invalid_input", "expires_in_ms cannot be negative"));
        }
        Some(0) => 0,
        Some(ms) => ms,
        None => DEFAULT_EXPIRES_IN_MS,
    };
    if ttl == 0 {
        return Ok(0);
    }
    Ok(now_ms.saturating_add(ttl))
}

pub(crate) fn is_one_shot_tool_grant(op: &Operation) -> bool {
    !op.tool_name.is_empty() && op.execute_service.is_empty()
}

pub(crate) fn is_expired(op: &Operation, now_ms: i64) -> bool {
    let expirable = op.state == OpState::Pending
        || (op.state == OpState::Approved && is_one_shot_tool_grant(op));
    expirable && op.expires_at_ms > 0 && op.expires_at_ms <= now_ms
}

pub(crate) fn should_run_immediately(actor: &Principal, class: OpClass) -> bool {
    matches!(actor, Principal::Owner) || class == OpClass::Auto
}

pub(crate) fn can_withdraw(op: &Operation, actor: &Principal) -> bool {
    match actor {
        Principal::Owner => true,
        Principal::Session { session } => op.actor.session_id() == Some(session.as_str()),
        _ => false,
    }
}

pub(crate) fn can_view_room(
    room_id: &str,
    actor: &Principal,
    requested_room: Option<&str>,
) -> bool {
    if room_id.is_empty() {
        return matches!(actor, Principal::Owner);
    }
    match requested_room {
        None | Some("") => matches!(actor, Principal::Owner),
        Some(requested_room) => requested_room == room_id,
    }
}

pub(crate) struct DedupKey<'a> {
    pub room_id: &'a str,
    pub requested_by: &'a str,
    pub actor: &'a Principal,
    pub kind: &'a str,
    pub args_sha256: &'a str,
}

pub(crate) fn find_live_pending_dedup(
    ops: &[Operation],
    key: &DedupKey<'_>,
    now_ms: i64,
) -> Option<usize> {
    ops.iter().position(|op| {
        op.state == OpState::Pending
            && !is_expired(op, now_ms)
            && op.room_id == key.room_id
            && op.requested_by == key.requested_by
            && &op.actor == key.actor
            && op.kind == key.kind
            && op.args_sha256 == key.args_sha256
    })
}

pub(crate) fn expire_pending_in_bucket(bucket: &mut OpBucket, now_ms: i64) -> Vec<String> {
    let mut expired = Vec::new();
    for op in &mut bucket.ops {
        if is_expired(op, now_ms) {
            op.state = OpState::Expired;
            op.updated_at_ms = now_ms;
            expired.push(op.id.clone());
        }
    }
    expired
}

pub(crate) fn recover_interrupted_in_bucket(bucket: &mut OpBucket, now_ms: i64) -> Vec<Operation> {
    let mut recovered = Vec::new();
    for op in &mut bucket.ops {
        let interrupted = match op.state {
            OpState::Running => true,
            OpState::Approved => !is_one_shot_tool_grant(op),
            _ => false,
        };
        if interrupted {
            op.state = OpState::Failed;
            op.updated_at_ms = now_ms;
            op.result = Some(OpResult {
                ok: false,
                summary: "operation interrupted before completion; remote state unknown".to_owned(),
                cause: "unknown_interrupted".to_owned(),
                output: serde_json::json!({
                    "ok": false,
                    "status": "unknown_interrupted",
                    "exit_code": null,
                    "truncated": false
                }),
            });
            recovered.push(op.clone());
        }
    }
    recovered
}

pub(crate) fn validate_client_id(raw: Option<&str>) -> Result<Option<String>, HostError> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().count() > CLIENT_ID_LIMIT {
        return Err(HostError::new(
            "invalid_input",
            format!("client_id exceeds {CLIENT_ID_LIMIT} characters"),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

pub(crate) fn validate_question_text(raw: &str, field: &str) -> Result<String, HostError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(HostError::new(
            "invalid_input",
            format!("{field} is required"),
        ));
    }
    if trimmed.chars().count() > QUESTION_TEXT_LIMIT {
        return Err(HostError::new(
            "invalid_input",
            format!("{field} exceeds {QUESTION_TEXT_LIMIT} characters"),
        ));
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn truncate_label(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            break;
        }
        out.push(ch);
    }
    out
}

pub(crate) fn sort_questions_for_list(questions: &[QuestionRecord]) -> Vec<QuestionRecord> {
    let mut pending: Vec<QuestionRecord> = questions
        .iter()
        .filter(|q| q.state == QuestionState::Pending)
        .cloned()
        .collect();
    pending.sort_by(|a, b| a.asked_at_ms.cmp(&b.asked_at_ms).then_with(|| a.id.cmp(&b.id)));

    let mut answered: Vec<QuestionRecord> = questions
        .iter()
        .filter(|q| q.state == QuestionState::Answered)
        .cloned()
        .collect();
    answered.sort_by(|a, b| b.asked_at_ms.cmp(&a.asked_at_ms).then_with(|| b.id.cmp(&a.id)));
    answered.truncate(QUESTION_ANSWERED_LIST_LIMIT);

    pending.extend(answered);
    pending
}

pub(crate) fn op_targets_closed_session(op: &Operation, closed: &BTreeSet<String>) -> bool {
    let active = op.state == OpState::Pending
        || (op.state == OpState::Approved && is_one_shot_tool_grant(op));
    if !active {
        return false;
    }
    if let Some(sid) = op.actor.session_id()
        && closed.contains(sid)
    {
        return true;
    }
    for field in ["session_id", "target_session_id", "session"] {
        if let Some(sid) = op.args.get(field).and_then(Value::as_str)
            && closed.contains(sid)
        {
            return true;
        }
    }
    false
}
