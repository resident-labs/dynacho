use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use nacho_contracts::services;
use nacho_contracts::timer::{
    CancelOwnerTimersReq, CancelTimerReq, CancelTimerRes, ScheduleTimerReq,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::host::{Host, call_json, call_void};
use crate::manifest::{ID, TICK_INTERVAL_MS, TICK_TIMER_ID, TOPIC_ROOMS_BATCH, TOPIC_ROOMS_TICK};

const MAX_BATCH_TIMERS: usize = 64 - 1;
static NEXT_BATCH_REGISTRATION: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
pub(crate) struct RoomsTimers(Mutex<Registrations>);

#[derive(Default)]
struct Registrations {
    batches: HashMap<String, BatchRegistration>,
    stopped: bool,
}

struct BatchRegistration {
    generation: u64,
    room_id: String,
    due: Instant,
}

fn batch_timer_id(session_id: &str) -> String {
    format!("dyna.rooms.batch.{session_id}")
}

impl Registrations {
    async fn admit_batch<H: Host + ?Sized>(&mut self, host: &H, session_id: &str) -> bool {
        if self.stopped {
            return false;
        }
        if self.batches.len() < MAX_BATCH_TIMERS || self.batches.contains_key(session_id) {
            return true;
        }
        let now = Instant::now();
        let Some((session, _)) = self.batches.iter().find(|(_, batch)| batch.due <= now) else {
            return false;
        };
        let id = session.clone();
        let req = CancelTimerReq {
            timer_id: batch_timer_id(&id),
        };
        if call_json::<_, _, CancelTimerRes>(host, services::TIMER, "cancel", &req)
            .await
            .is_err()
        {
            return false;
        }
        if let Some(batch) = self.batches.remove(&id) {
            host.spawn_wake(batch.room_id, id);
        }
        true
    }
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
        if !timers.admit_batch(host, session_id).await {
            return;
        }
        let generation = NEXT_BATCH_REGISTRATION.fetch_add(1, Ordering::Relaxed);
        let delay_ms = deadline_ms.saturating_sub(host.now_ms()).max(1) as u64;
        let batch = BatchRegistration {
            generation,
            room_id: room_id.to_owned(),
            due: Instant::now() + Duration::from_millis(delay_ms),
        };
        let req = ScheduleTimerReq {
            timer_id: Some(batch_timer_id(session_id)),
            delay_ms,
            topic: TOPIC_ROOMS_BATCH.to_owned(),
            payload: json!({ "room_id": room_id, "session_id": session_id, "registration": generation }),
            owner_plugin_id: ID.to_owned(),
        };
        let previous = timers.batches.insert(session_id.to_owned(), batch);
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
        let (Some(session_id), Some(generation)) = (
            payload["session_id"].as_str(),
            payload["registration"].as_u64(),
        ) else {
            return;
        };
        let mut timers = self.0.lock().await;
        if timers
            .batches
            .get(session_id)
            .is_some_and(|batch| batch.generation == generation)
            && let Some(batch) = timers.batches.remove(session_id)
        {
            host.spawn_wake(batch.room_id, session_id.to_owned());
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
