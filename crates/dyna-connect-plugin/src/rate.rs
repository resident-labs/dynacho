use std::collections::HashMap;

#[derive(Debug, Default)]
pub(crate) struct RateLimiter {
    entries: HashMap<String, RateWindow>,
}

#[derive(Debug, Clone, Copy)]
struct RateWindow {
    start: i64,
    count: u32,
}

impl RateLimiter {
    pub(crate) fn allow(&mut self, key: &str, limit: u32, now_secs: i64) -> bool {
        self.entries
            .retain(|_, window| now_secs.saturating_sub(window.start) < 60 && now_secs >= window.start);
        let entry = self
            .entries
            .entry(key.to_owned())
            .or_insert(RateWindow {
                start: now_secs,
                count: 0,
            });
        if now_secs.saturating_sub(entry.start) >= 60 || now_secs < entry.start {
            *entry = RateWindow {
                start: now_secs,
                count: 0,
            };
        }
        entry.count = entry.count.saturating_add(1);
        entry.count <= limit
    }
}
