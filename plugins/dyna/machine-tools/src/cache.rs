use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use dyna_machines_contracts::ExecStatus;

pub(crate) const MAX_ENTRIES: usize = 64;
pub(crate) const TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Debug, Clone)]
pub(crate) struct CachedOutput {
    pub op_id: String,
    pub requester_session: String,
    pub status: ExecStatus,
    pub exit_code: Option<i32>,
    pub truncated: bool,
    pub stdout: String,
    pub stderr: String,
    pub inserted_at: Instant,
}

#[derive(Default)]
pub(crate) struct OutputCache {
    entries: Mutex<VecDeque<CachedOutput>>,
}

impl OutputCache {
    pub(crate) fn insert(&self, entry: CachedOutput) {
        self.insert_at(entry, Instant::now());
    }

    pub(crate) fn get(&self, op_id: &str) -> Option<CachedOutput> {
        self.get_at(op_id, Instant::now())
    }

    pub(crate) fn insert_at(&self, mut entry: CachedOutput, now: Instant) {
        entry.inserted_at = now;
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        evict_expired(&mut guard, now);
        guard.retain(|existing| existing.op_id != entry.op_id);
        while guard.len() >= MAX_ENTRIES {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    pub(crate) fn get_at(&self, op_id: &str, now: Instant) -> Option<CachedOutput> {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        evict_expired(&mut guard, now);
        guard.iter().find(|entry| entry.op_id == op_id).cloned()
    }
}

fn evict_expired(entries: &mut VecDeque<CachedOutput>, now: Instant) {
    entries.retain(|entry| now.saturating_duration_since(entry.inserted_at) < TTL);
}
