use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) struct JobsState {
    counter: AtomicU64,
    systemd_hosts: Mutex<BTreeMap<String, bool>>,
}

impl JobsState {
    pub(crate) fn new() -> Self {
        Self {
            counter: AtomicU64::new(0),
            systemd_hosts: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn next_id(&self, now_ms: i64) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        format!("j{now_ms:x}{n:x}")
    }

    pub(crate) fn cached_systemd(&self, host_id: &str) -> Option<bool> {
        self.systemd_hosts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(host_id)
            .copied()
    }

    pub(crate) fn set_systemd(&self, host_id: &str, ok: bool) {
        self.systemd_hosts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(host_id.to_owned(), ok);
    }
}

impl Default for JobsState {
    fn default() -> Self {
        Self::new()
    }
}
