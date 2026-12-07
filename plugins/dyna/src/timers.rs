use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use nacho_contracts::services;
use nacho_contracts::timer::{CancelOwnerTimersReq, ScheduleTimerReq};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::host::{Host, call_void};
use crate::manifest::{ID, TICK_INTERVAL_MS, TICK_TIMER_ID, TOPIC_ROOMS_BATCH, TOPIC_ROOMS_TICK};

const MAX_BATCH_TIMERS: usize = 64 - 1;
static NEXT_BATCH_REGISTRATION: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
pub(crate) struct RoomsTimers(Mutex<Registrations>);

#[derive(Default)]
struct Registrations {
    batches: HashMap<String, u64>,
    stopped: bool,
}

impl RoomsTimers {
    pub(crate) async fn schedule_batch<H: Host + ?Sized>(
        &self,
        host: &H,
        room_id: &str,
        session_id: &str,
        deadline_ms: i64,
    ) {
        let mut timers = self.0.lock().await;
        if timers.stopped
            || (timers.batches.len() >= MAX_BATCH_TIMERS
                && !timers.batches.contains_key(session_id))
        {
            return;
        }
        let registration = NEXT_BATCH_REGISTRATION.fetch_add(1, Ordering::Relaxed);
        let req = ScheduleTimerReq {
            timer_id: Some(format!("dyna.rooms.batch.{session_id}")),
            delay_ms: deadline_ms.saturating_sub(host.now_ms()).max(1) as u64,
            topic: TOPIC_ROOMS_BATCH.to_owned(),
            payload: json!({ "room_id": room_id, "session_id": session_id, "registration": registration }),
            owner_plugin_id: ID.to_owned(),
        };
        let previous = timers.batches.insert(session_id.to_owned(), registration);
        if call_void(host, services::TIMER, "schedule", &req)
            .await
            .is_err()
        {
            match previous {
                Some(previous) => {
                    timers.batches.insert(session_id.to_owned(), previous);
                }
                None => {
                    timers.batches.remove(session_id);
                }
            }
        }
    }

    pub(crate) async fn on_batch<H: Host + ?Sized>(&self, host: &H, payload: Value) {
        let (Some(room_id), Some(session_id), Some(registration)) = (
            payload["room_id"].as_str(),
            payload["session_id"].as_str(),
            payload["registration"].as_u64(),
        ) else {
            return;
        };
        let mut timers = self.0.lock().await;
        if timers.batches.get(session_id) == Some(&registration) {
            timers.batches.remove(session_id);
            host.spawn_wake(room_id.to_owned(), session_id.to_owned());
        }
    }

    pub(crate) async fn schedule_tick<H: Host + ?Sized>(&self, host: &H) {
        let timers = self.0.lock().await;
        if timers.stopped {
            return;
        }
        let req = ScheduleTimerReq {
            timer_id: Some(TICK_TIMER_ID.to_owned()),
            delay_ms: TICK_INTERVAL_MS,
            topic: TOPIC_ROOMS_TICK.to_owned(),
            payload: json!({}),
            owner_plugin_id: ID.to_owned(),
        };
        let _ = call_void(host, services::TIMER, "schedule", &req).await;
    }

    pub(crate) async fn stop<H: Host + ?Sized>(&self, host: &H) {
        let mut timers = self.0.lock().await;
        timers.stopped = true;
        timers.batches.clear();
        let req = CancelOwnerTimersReq {
            owner_plugin_id: ID.to_owned(),
        };
        let _ = call_void(host, services::TIMER, "cancel_owner", &req).await;
    }
}
