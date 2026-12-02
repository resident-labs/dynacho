use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveTurn {
    pub provider_id: String,
    pub model: String,
    pub account_id: String,
    pub continuing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingHandoff {
    pub session_id: String,
    pub provider_id: String,
    pub from_account_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Default)]
pub(crate) struct PoolState {
    active_turns: Mutex<HashMap<(String, u64), ActiveTurn>>,
    latest_session_turn: Mutex<HashMap<String, ActiveTurn>>,
    pending_handoffs: Mutex<HashMap<String, PendingHandoff>>,
}

impl PoolState {
    pub(crate) fn record_turn(&self, session_id: &str, turn_id: u64, turn: ActiveTurn) {
        self.active_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((session_id.to_owned(), turn_id), turn.clone());
        self.latest_session_turn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session_id.to_owned(), turn);
    }

    pub(crate) fn take_turn(&self, session_id: &str, turn_id: Option<u64>) -> Option<ActiveTurn> {
        let mut by_key = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
        let found = turn_id
            .and_then(|id| by_key.remove(&(session_id.to_owned(), id)))
            .or_else(|| {
                let mut latest = self
                    .latest_session_turn
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                latest.remove(session_id)
            });
        if found.is_some()
            && let Some(id) = turn_id
        {
            let mut latest = self
                .latest_session_turn
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !by_key.keys().any(|(sid, tid)| sid == session_id && *tid != id) {
                latest.remove(session_id);
            }
        }
        found
    }

    pub(crate) fn record_handoff(&self, handoff: PendingHandoff) {
        self.pending_handoffs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(handoff.session_id.clone(), handoff);
    }

    pub(crate) fn get_handoff(&self, session_id: &str) -> Option<PendingHandoff> {
        self.pending_handoffs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .cloned()
    }

    pub(crate) fn take_handoff(&self, session_id: &str) -> Option<PendingHandoff> {
        self.pending_handoffs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id)
    }

    pub(crate) fn clear_session(&self, session_id: &str) {
        self.active_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(sid, _), _| sid != session_id);
        self.latest_session_turn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
        self.pending_handoffs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }
}
