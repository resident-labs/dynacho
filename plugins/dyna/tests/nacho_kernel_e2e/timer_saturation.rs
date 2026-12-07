use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dyna_rooms::DynaRoomsNativePlugin;
use nacho_contracts::services;
use nacho_host_local::capabilities::LocalTimerPlugin;
use nacho_kernel::{
    BoxFuture, Context, InterceptOutcome, Kernel, KernelError, Manifest, Payload, PluginInstance,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::quota_wait::{assert_budget_full, mount, verify_next_tick_drains_completion};
use super::support::{
    MockCodeModePlugin, MockLlmPlugin, SERVICE_ROOMS, call_json, create_room_ids, mount_base_kernel,
};
use super::wait_for_llm_calls;

const TICK: &str = "dyna.rooms.tick";
const NOTICE: &str = "Pending batched notice";
const OVERFLOW: &str = "Pending notice for session 64";

// LocalTimerPlugin removes the one-shot before publishing. Hold the publication, not
// a guessed point in virtual time, so a real Rooms wake runs in the vacant slot.
#[derive(Default)]
struct TickGate {
    entered: Notify,
    release: Notify,
    handled: Notify,
    seen: AtomicBool,
}

impl PluginInstance for TickGate {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.tick_gate".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![],
            requires: vec![],
        }
    }

    fn mount<'a>(&'a self, ctx: Context, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.intercept(TICK, 0)?;
            // Mounted after Rooms: receipt follows the real Rooms tick handler.
            let _ = ctx.subscribe(TICK)?;
            Ok(())
        })
    }

    fn on_intercept<'a>(
        &'a self,
        _: &'a str,
        data: Payload,
    ) -> BoxFuture<'a, Result<InterceptOutcome, KernelError>> {
        Box::pin(async move {
            if !self.seen.swap(true, Ordering::Relaxed) {
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(InterceptOutcome::Pass(data))
        })
    }

    fn on_event<'a>(&'a self, _: &'a str, _: Payload) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.handled.notify_one();
            Ok(())
        })
    }
}

async fn mount_timer_kernel(llm: Arc<MockLlmPlugin>) -> Result<Kernel, KernelError> {
    let kernel = mount_base_kernel(llm, Arc::new(MockCodeModePlugin::default())).await?;
    mount(&kernel, LocalTimerPlugin::new(kernel.clone())).await?;
    mount(&kernel, DynaRoomsNativePlugin::new()).await?;
    Ok(kernel)
}

// Rooms deadlines use epoch milliseconds; LocalTimerPlugin sleeps on paused Tokio time.
// Set the persisted turn boundary explicitly without sleeping on the host clock.
async fn set_last_turn_end(
    kernel: &Kernel,
    session: &str,
    ended_ms: i64,
) -> Result<(), KernelError> {
    let location = json!({"namespace": "dyna_rooms_sess", "key": format!("sess:{session}")});
    let record: Value = call_json(kernel, services::STORAGE, "kv_get", location.clone()).await?;
    let mut put = location;
    put["value"] = record["value"].clone();
    assert!(put["value"].is_object());
    put["value"]["last_turn_ended_ms"] = json!(ended_ms);
    let _: Value = call_json(kernel, services::STORAGE, "kv_put", put).await?;
    Ok(())
}

async fn post_batch(kernel: &Kernel, ended_ms: i64, text: &str) -> Result<String, KernelError> {
    let (room, session) = create_room_ids(kernel).await?;
    set_last_turn_end(kernel, &session, ended_ms).await?;
    let _: Value = call_json(
        kernel,
        SERVICE_ROOMS,
        "post_notice",
        json!({
            "room_id": room, "target_session_id": session, "text": text, "immediate": false,
        }),
    )
    .await?;
    Ok(session)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
        .try_into()
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn minute_tick_survives_a_batch_claiming_its_expired_slot() -> Result<(), KernelError> {
    let llm = Arc::new(MockLlmPlugin::default());
    let kernel = mount_timer_kernel(llm.clone()).await?;
    let gate = Arc::new(TickGate::default());
    let _ = kernel
        .register_plugin(gate.clone(), Payload::empty())
        .await?;

    // Keep all batch deadlines beyond both minute boundaries so none can free
    // capacity while this test is exercising the tick's one-shot lifetime.
    let ended_ms = now_ms() + 180_000;
    for _ in 0..63 {
        post_batch(&kernel, ended_ms, NOTICE).await?;
    }
    // In paused time this drains runnable wake tasks without expiring the tick.
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_budget_full(&kernel).await;

    tokio::time::timeout(Duration::from_secs(61), gate.entered.notified())
        .await
        .expect("first minute timer did not publish");
    let overflow = post_batch(&kernel, ended_ms, OVERFLOW).await?;
    tokio::time::sleep(Duration::from_millis(1)).await;
    gate.release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), gate.handled.notified())
        .await
        .expect("first minute tick did not finish");
    assert!(llm.recorded().is_empty());

    // Only the *next* tick can drain this new completion and recover the overflow
    // notice once its wall-clock batch deadline has passed. No new input or remount.
    set_last_turn_end(&kernel, &overflow, 1).await?;
    llm.push("Handled the overflow", vec![]);
    verify_next_tick_drains_completion(&kernel).await?;
    let calls = wait_for_llm_calls(&llm, 1).await?;
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0]
            .messages
            .iter()
            .any(|m| m.content.contains(OVERFLOW))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn admitted_batch_wakes_before_the_minute_sweep() -> Result<(), KernelError> {
    let llm = Arc::new(MockLlmPlugin::default());
    llm.push("Handled the batch", vec![]);
    let kernel = mount_timer_kernel(llm.clone()).await?;
    let session = post_batch(&kernel, now_ms() - 30_000, NOTICE).await?;
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(llm.recorded().is_empty());
    set_last_turn_end(&kernel, &session, 1).await?;
    tokio::time::sleep(Duration::from_secs(31)).await;
    let calls = wait_for_llm_calls(&llm, 1).await?;
    assert_eq!(calls.len(), 1);
    assert!(calls[0].messages.iter().any(|m| m.content.contains(NOTICE)));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn expired_registrations_are_reclaimed_after_timer_provider_restart()
-> Result<(), KernelError> {
    let llm = Arc::new(MockLlmPlugin::default());
    let kernel = mount_timer_kernel(llm.clone()).await?;
    let gate = Arc::new(TickGate::default());
    let _ = kernel
        .register_plugin(gate.clone(), Payload::empty())
        .await?;
    let ended_ms = now_ms() + 180_000;
    let mut sessions = Vec::new();
    for _ in 0..63 {
        sessions.push(post_batch(&kernel, ended_ms, NOTICE).await?);
    }
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert_budget_full(&kernel).await;

    kernel.disable("nacho.host.timer-local").await?;
    for session in sessions {
        set_last_turn_end(&kernel, &session, 1).await?;
    }
    tokio::time::sleep(Duration::from_secs(241)).await;
    kernel.enable("nacho.host.timer-local").await?;
    assert!(llm.recorded().is_empty());

    llm.push("Processed the expired registration", vec![]);
    let fresh = post_batch(&kernel, now_ms() - 30_000, OVERFLOW).await?;
    let calls = wait_for_llm_calls(&llm, 1).await?;
    assert_eq!(calls.len(), 1);
    assert!(calls[0].messages.iter().any(|m| m.content.contains(NOTICE)));

    llm.push("Processed the newly admitted batch", vec![]);
    set_last_turn_end(&kernel, &fresh, 1).await?;
    tokio::time::sleep(Duration::from_secs(31)).await;
    let calls = wait_for_llm_calls(&llm, 2).await?;
    assert_eq!(calls.len(), 2);
    assert!(
        calls[1]
            .messages
            .iter()
            .any(|m| m.content.contains(OVERFLOW))
    );
    assert!(!gate.seen.load(Ordering::Relaxed));
    Ok(())
}
