use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nacho_contracts::storage::KvPutReq;
use nacho_contracts::{services, topics};
use nacho_kernel::{Context, Payload};
use serde_json::{Value, json};

pub const STREAM_NS: &str = "loop_stream";
pub const FLUSH_INTERVAL: Duration = Duration::from_millis(16);

#[derive(Clone, Default)]
pub struct StreamContext(Arc<Mutex<Option<Context>>>);

impl StreamContext {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, ctx: Context) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(ctx);
    }

    pub fn take(&self) -> Option<Context> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    pub fn get(&self) -> Option<Context> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

pub struct StreamDraft {
    ctx: StreamContext,
    session_id: Option<String>,
    interval: Duration,
    text: String,
    pending: String,
    last_flush: Option<Instant>,
}

impl StreamDraft {
    pub fn new(ctx: &StreamContext, session_id: Option<&str>) -> Self {
        Self {
            ctx: ctx.clone(),
            session_id: session_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            interval: FLUSH_INTERVAL,
            text: String::new(),
            pending: String::new(),
            last_flush: None,
        }
    }

    pub fn with_interval(mut self, interval: Duration) -> Self {
        self.interval = interval;
        self
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn push(&mut self, delta: &str) {
        if self.session_id.is_none() || delta.is_empty() {
            return;
        }
        self.text.push_str(delta);
        self.pending.push_str(delta);
    }

    pub async fn tick(&mut self) {
        let due = self
            .last_flush
            .is_none_or(|at| at.elapsed() >= self.interval);
        if self.pending.is_empty() || !due {
            return;
        }
        self.flush().await;
    }

    pub async fn finish(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        self.flush().await;
    }

    async fn flush(&mut self) {
        self.last_flush = Some(Instant::now());
        let pending = std::mem::take(&mut self.pending);
        let Some(session_id) = self.session_id.as_deref() else {
            return;
        };
        let Some(ctx) = self.ctx.get() else {
            return;
        };
        let put = KvPutReq {
            namespace: STREAM_NS.to_owned(),
            key: session_id.to_owned(),
            value: Value::String(self.text.clone()),
        };
        if let Ok(payload) = Payload::json(&put) {
            let _ = ctx.call_service(services::STORAGE, "kv_put", payload).await;
        }
        let event = json!({
            "session_id": session_id,
            "delta": pending,
            "text": self.text,
        });
        if let Ok(payload) = Payload::json(&event) {
            let _ = ctx.emit(topics::AGENT_DELTA, payload).await;
        }
        let ui = json!({ "kind": "stream", "session_id": session_id });
        if let Ok(payload) = Payload::json(&ui) {
            let _ = ctx.emit(topics::UI_UPDATED, payload).await;
        }
    }
}
