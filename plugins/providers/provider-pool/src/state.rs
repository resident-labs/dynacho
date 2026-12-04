use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveTurn {
    pub provider_id: String,
    pub model: String,
    pub account_id: String,
    pub continuing: bool,
}

#[derive(Default)]
pub(crate) struct PoolState {
    active_turns: Mutex<HashMap<(String, u64), ActiveTurn>>,
    latest_session_turn: Mutex<HashMap<String, ActiveTurn>>,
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
            if !by_key
                .keys()
                .any(|(sid, tid)| sid == session_id && *tid != id)
            {
                latest.remove(session_id);
            }
        }
        found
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
    }
}
