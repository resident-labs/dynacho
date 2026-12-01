use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) struct JobsState {
    counter: AtomicU64,
}

impl JobsState {
    pub(crate) fn new() -> Self {
        Self {
            counter: AtomicU64::new(0),
        }
    }

    pub(crate) fn next_id(&self, now_ms: i64) -> String {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        format!("j{now_ms:x}{n:x}")
    }
}

impl Default for JobsState {
    fn default() -> Self {
        Self::new()
    }
}
