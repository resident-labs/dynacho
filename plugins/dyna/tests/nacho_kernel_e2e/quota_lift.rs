use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nacho_contracts::services;
use nacho_contracts::timer::{CancelOwnerTimersRes, CancelTimerRes};
use nacho_kernel::{BoxFuture, Context, Kernel, KernelError, Manifest, Payload, PluginInstance};
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::{create_room_ids, mount_rooms_kernel};
use crate::support::{MockCodeModePlugin, MockLlmPlugin, SERVICE_ROOMS, call_json};

const ACCOUNTS_SERVICE: &str = "service.dyna_accounts";
const LIMIT_CLEARED_TOPIC: &str = "dyna.accounts.limit_cleared";
const SESSION_NS: &str = "dyna_rooms_sess";

#[derive(Default)]
struct MockAccountsPlugin {
    replies: Mutex<VecDeque<Value>>,
    default_reply: Mutex<Option<Value>>,
    calls: Mutex<Vec<Value>>,
    hold_next: Mutex<Option<(Arc<Notify>, Arc<Notify>)>>,
    tick_finished: Notify,
}

impl PluginInstance for MockAccountsPlugin {
    fn describe(&self) -> Manifest {
        Manifest {
            id: "test.accounts".to_owned(),
            version: "0.1.0".to_owned(),
            provides: vec![ACCOUNTS_SERVICE.to_owned()],
            requires: Vec::new(),
        }
    }

    fn mount<'a>(
        &'a self,
        ctx: Context,
        _config: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            let _ = ctx.provide_service(ACCOUNTS_SERVICE)?;
            let _ = ctx.subscribe("dyna.rooms.tick")?;
            Ok(())
        })
    }

    fn on_event<'a>(
        &'a self,
        _topic: &'a str,
        _data: Payload,
    ) -> BoxFuture<'a, Result<(), KernelError>> {
        Box::pin(async move {
            self.tick_finished.notify_one();
            Ok(())
        })
    }

    fn invoke_service<'a>(
        &'a self,
        _service: &'a str,
        method: &'a str,
        input: Payload,
    ) -> BoxFuture<'a, Result<Payload, KernelError>> {
        Box::pin(async move {
            if method == "list_account_providers" {
                return Payload::json(&json!({ "providers": [] }));
            }
            if method != "start_availability" {
                return Err(KernelError::plugin("unknown_method", method));
            }
            let input: Value = input.parse_json()?;
            self.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(input);
            let hold = self
                .hold_next
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some((entered, release)) = hold {
                entered.notify_one();
                release.notified().await;
            }
            let reply = self
                .replies
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front()
                .or_else(|| {
                    self.default_reply
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                })
                .unwrap_or_else(|| json!({ "kind": "not_deferred" }));
            Payload::json(&reply)
        })
    }
}

impl MockAccountsPlugin {
    fn new(reply: Value) -> Self {
        Self {
            default_reply: Mutex::new(Some(reply)),
            ..Self::default()
        }
    }

    fn set_default(&self, reply: Value) {
        *self.default_reply.lock().unwrap_or_else(|e| e.into_inner()) = Some(reply);
    }

    fn hold_next_call(&self) -> (Arc<Notify>, Arc<Notify>) {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        *self.hold_next.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((entered.clone(), release.clone()));
        (entered, release)
    }

    fn calls(&self) -> Vec<Value> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn retry_time_ms() -> i64 {
    now_ms() + 3_600_000
}

async fn stored_wait(kernel: &Kernel, session_id: &str) -> Result<Value, KernelError> {
    let res: Value = call_json(
        kernel,
        services::STORAGE,
        "kv_get",
        json!({ "namespace": SESSION_NS, "key": format!("sess:{session_id}") }),
    )
    .await?;
    Ok(res
        .get("value")
        .and_then(|value| value.get("availability_wait"))
        .cloned()
        .unwrap_or(Value::Null))
}

async fn wait_for_wait_record(kernel: &Kernel, session_id: &str) -> Result<Value, KernelError> {
    for _ in 0..300 {
        let wait = stored_wait(kernel, session_id).await?;
        if !wait.is_null() {
            return Ok(wait);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(Value::Null)
}

async fn owner_dm(
    kernel: &Kernel,
    room_id: &str,
    session_id: &str,
    text: &str,
) -> Result<(), KernelError> {
    let _: Value = call_json(
        kernel,
        SERVICE_ROOMS,
        "owner_dm",
        json!({ "room_id": room_id, "session_id": session_id, "text": text }),
    )
    .await?;
    Ok(())
}

async fn wait_until<F>(mut check: F) -> bool
where
    F: FnMut() -> bool,
{
    for _ in 0..300 {
        if check() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

#[tokio::test]
async fn a_limit_cleared_signal_lifts_a_stored_wait_and_resumes_once() {
    let retry_at = retry_time_ms();
    let llm = Arc::new(MockLlmPlugin::default());
    llm.push("done", Vec::new());
    let accounts = Arc::new(MockAccountsPlugin::new(
        json!({ "kind": "timed_quota", "retry_at_ms": retry_at }),
    ));
    let (kernel, _rooms) =
        mount_rooms_kernel(Arc::clone(&llm), Arc::new(MockCodeModePlugin::default()))
            .await
            .unwrap();
    let _ = kernel
        .register_plugin(accounts.clone(), Payload::empty())
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    owner_dm(&kernel, &room_id, &root_id, "go").await.unwrap();

    let probed = wait_until(|| accounts.calls().len() == 1).await;
    assert!(probed, "a fresh start asks the accounts service first");
    let wait = wait_for_wait_record(&kernel, &root_id).await.unwrap();
    assert_eq!(wait["retry_at_ms"], retry_at, "the stall is stored: {wait}");
    assert!(
        llm.recorded().is_empty(),
        "a deferred start dispatches no turn"
    );

    accounts.set_default(json!({ "kind": "not_deferred" }));
    let _ = kernel
        .emit(LIMIT_CLEARED_TOPIC, Payload::empty())
        .await
        .unwrap();

    let resumed = wait_until(|| !llm.recorded().is_empty()).await;
    assert!(resumed, "the lift resumes the stored wait");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(llm.recorded().len(), 1, "the lift resumes the turn once");
    assert_eq!(stored_wait(&kernel, &root_id).await.unwrap(), Value::Null);
}

#[tokio::test]
async fn a_clear_between_the_probe_and_the_registration_leaves_no_stale_wait() {
    let retry_at = retry_time_ms();
    let llm = Arc::new(MockLlmPlugin::default());
    llm.push("done", Vec::new());
    let accounts = Arc::new(MockAccountsPlugin::new(json!({ "kind": "not_deferred" })));
    accounts
        .replies
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(json!({ "kind": "timed_quota", "retry_at_ms": retry_at }));
    let (entered, release) = accounts.hold_next_call();
    let kernel = mount_with_real_timer(llm.clone()).await.unwrap();
    let _ = kernel
        .register_plugin(accounts.clone(), Payload::empty())
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    owner_dm(&kernel, &room_id, &root_id, "go").await.unwrap();

    let seen = tokio::time::timeout(Duration::from_secs(2), entered.notified()).await;
    assert!(
        seen.is_ok(),
        "the fresh start probes availability before it claims"
    );
    let _ = kernel
        .emit(LIMIT_CLEARED_TOPIC, Payload::empty())
        .await
        .unwrap();
    let (reprobe, release_reprobe) = accounts.hold_next_call();
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), reprobe.notified())
        .await
        .expect("the raced registration rechecks availability");
    assert_eq!(accounts.calls().len(), 2);
    assert!(
        llm.recorded().is_empty(),
        "no turn before the recheck returns"
    );
    assert_eq!(
        stored_wait(&kernel, &root_id).await.unwrap(),
        Value::Null,
        "no stale wait outlives the clear"
    );
    release_reprobe.notify_one();

    let resumed = wait_until(|| !llm.recorded().is_empty()).await;
    assert!(
        resumed,
        "the recheck finds the quota clear and starts the turn"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(llm.recorded().len(), 1, "the turn starts once");
}

#[tokio::test]
async fn a_timed_recheck_a_lift_and_a_post_start_the_turn_once() {
    let retry_at = now_ms() + 1_000;
    let llm = Arc::new(MockLlmPlugin::default());
    llm.push("done", Vec::new());
    let accounts = Arc::new(MockAccountsPlugin::new(
        json!({ "kind": "timed_quota", "retry_at_ms": retry_at }),
    ));
    let (kernel, _rooms) =
        mount_rooms_kernel(Arc::clone(&llm), Arc::new(MockCodeModePlugin::default()))
            .await
            .unwrap();
    let _ = kernel
        .register_plugin(accounts.clone(), Payload::empty())
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    owner_dm(&kernel, &room_id, &root_id, "go").await.unwrap();
    let probed = wait_until(|| accounts.calls().len() == 1).await;
    assert!(probed, "a fresh start asks the accounts service first");
    let wait = wait_for_wait_record(&kernel, &root_id).await.unwrap();
    let deadline = wait["retry_at_ms"].as_i64().expect("the stall is stored");
    assert!(llm.recorded().is_empty());

    let now = now_ms();
    tokio::time::sleep(Duration::from_millis((deadline - now).max(0) as u64 + 1)).await;
    accounts.set_default(json!({ "kind": "not_deferred" }));
    let timer = kernel.emit("dyna.rooms.tick", Payload::json(&json!({})).unwrap());
    let lift = kernel.emit(LIMIT_CLEARED_TOPIC, Payload::empty());
    let post = owner_dm(&kernel, &room_id, &root_id, "still there?");
    let (timer, lift, post) = tokio::join!(timer, lift, post);
    timer.unwrap();
    lift.unwrap();
    post.unwrap();

    let resumed = wait_until(|| !llm.recorded().is_empty()).await;
    assert!(resumed, "the cleared quota resumes the queued input");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        llm.recorded().len(),
        1,
        "the timer, the lift and a post start one turn, never two"
    );
    assert_eq!(stored_wait(&kernel, &root_id).await.unwrap(), Value::Null);
}

const PROFILES_CHANGED_TOPIC: &str = "dyna.profiles.changed";

#[tokio::test]
async fn a_profile_change_reprobes_a_deferred_session_through_the_kernel() {
    let retry_at = retry_time_ms();
    let llm = Arc::new(MockLlmPlugin::default());
    llm.push("done", Vec::new());
    let accounts = Arc::new(MockAccountsPlugin::new(
        json!({ "kind": "timed_quota", "retry_at_ms": retry_at }),
    ));
    let (kernel, _rooms) =
        mount_rooms_kernel(Arc::clone(&llm), Arc::new(MockCodeModePlugin::default()))
            .await
            .unwrap();
    let _ = kernel
        .register_plugin(accounts.clone(), Payload::empty())
        .await
        .unwrap();
    let (room_id, root_id) = create_room_ids(&kernel).await.unwrap();
    owner_dm(&kernel, &room_id, &root_id, "go").await.unwrap();

    let probed = wait_until(|| accounts.calls().len() == 1).await;
    assert!(probed, "a fresh start asks the accounts service first");
    let wait = wait_for_wait_record(&kernel, &root_id).await.unwrap();
    assert_eq!(wait["retry_at_ms"], retry_at, "the stall is stored: {wait}");

    let payload = Payload::json(&json!({ "name": "mock" })).unwrap();
    let _ = kernel.emit(PROFILES_CHANGED_TOPIC, payload).await.unwrap();

    let reprobed = wait_until(|| accounts.calls().len() == 2).await;
    assert!(
        reprobed,
        "a profile change rechecks the deferred session: {:?}",
        accounts.calls()
    );
    assert!(
        llm.recorded().is_empty(),
        "a recheck while still deferred dispatches no turn"
    );
    let again = wait_for_wait_record(&kernel, &root_id).await.unwrap();
    assert_eq!(
        again["retry_at_ms"], retry_at,
        "the recheck keeps the stored round: {again}"
    );
}

const TICK: Duration = Duration::from_secs(60);
const PRESSURE_TIMERS: usize = 63;

#[tokio::test(start_paused = true)]
async fn periodic_tick_retries_more_than_64_waits_under_timer_pressure() -> Result<(), KernelError>
{
    const COUNT: usize = 66;
    let llm = Arc::new(MockLlmPlugin::default());
    let kernel = mount_with_real_timer(llm.clone()).await?;
    fill_rooms_timer_budget(&kernel).await?;

    let accounts = Arc::new(MockAccountsPlugin::default());
    let _ = kernel
        .register_plugin(accounts.clone(), Payload::empty())
        .await?;
    let (housekeeping_room, housekeeping_sid) = create_paused_room(&kernel).await?;

    let (sessions, retry_at) = register_quota_waits(&kernel, &llm, &accounts, COUNT).await?;
    assert_eq!(accounts.calls().len(), COUNT);
    assert_rooms_timer_budget_full(&kernel).await;

    accounts.set_default(json!({ "kind": "not_deferred" }));
    tick_and_assert_completion_drained(
        &kernel,
        &accounts.tick_finished,
        (&housekeeping_room, &housekeeping_sid),
        "first",
    )
    .await?;
    assert!(
        now_ms() < retry_at,
        "the first tick ran before the quota deadline"
    );
    assert_eq!(
        accounts.calls().len(),
        COUNT,
        "the tick did not reprobe early"
    );
    assert!(llm.recorded().is_empty(), "the tick did not bypass quota");
    assert_rooms_timer_budget_full(&kernel).await;

    cross_deadline(retry_at).await;
    assert_eq!(
        accounts.calls().len(),
        COUNT,
        "no quota timer ran between ticks"
    );

    tick_and_assert_completion_drained(
        &kernel,
        &accounts.tick_finished,
        (&housekeeping_room, &housekeeping_sid),
        "second",
    )
    .await?;
    assert!(
        wait_until(|| llm.recorded().len() >= COUNT).await,
        "the next real Rooms tick rechecks every due wait"
    );
    for (_, session) in &sessions {
        assert!(stored_wait(&kernel, session).await?.is_null());
    }
    assert_eq!(llm.recorded().len(), COUNT);
    assert_eq!(accounts.calls().len(), 2 * COUNT);
    assert_rooms_timer_budget_full(&kernel).await;

    verify_pressure_timers(&kernel).await
}

async fn fill_rooms_timer_budget(kernel: &Kernel) -> Result<(), KernelError> {
    for n in 0..PRESSURE_TIMERS {
        schedule_pressure_timer(kernel, n).await?;
    }
    assert_rooms_timer_budget_full(kernel).await;
    Ok(())
}

async fn create_paused_room(kernel: &Kernel) -> Result<(String, String), KernelError> {
    let (room_id, session_id) = create_room_ids(kernel).await?;
    let _: Value = call_json(
        kernel,
        SERVICE_ROOMS,
        "owner_set_paused",
        json!({ "room_id": room_id, "paused": true }),
    )
    .await?;
    Ok((room_id, session_id))
}

async fn cross_deadline(retry_at: i64) {
    tokio::time::resume();
    tokio::time::sleep(Duration::from_millis(
        (retry_at - now_ms()).max(0) as u64 + 2,
    ))
    .await;
    tokio::time::pause();
    assert!(now_ms() >= retry_at);
}

async fn register_quota_waits(
    kernel: &Kernel,
    llm: &MockLlmPlugin,
    accounts: &MockAccountsPlugin,
    count: usize,
) -> Result<(Vec<(String, String)>, i64), KernelError> {
    let mut sessions = Vec::new();
    for _ in 0..count {
        sessions.push(create_room_ids(kernel).await?);
        llm.push("done", Vec::new());
    }
    let retry_at = now_ms() + 5_000;
    accounts.set_default(json!({ "kind": "timed_quota", "retry_at_ms": retry_at }));
    for (room, session) in &sessions {
        owner_dm(kernel, room, session, "go").await?;
    }
    for (_, session) in &sessions {
        assert_eq!(
            wait_for_wait_record(kernel, session).await?["retry_at_ms"],
            retry_at
        );
    }
    Ok((sessions, retry_at))
}

async fn verify_pressure_timers(kernel: &Kernel) -> Result<(), KernelError> {
    for n in 0..PRESSURE_TIMERS {
        let result: CancelTimerRes = call_json(
            kernel,
            services::TIMER,
            "cancel",
            json!({ "timer_id": pressure_timer_id(n) }),
        )
        .await?;
        assert!(result.cancelled, "pressure timer {n} was not displaced");
    }
    let result: CancelOwnerTimersRes = call_json(
        kernel,
        services::TIMER,
        "cancel_owner",
        json!({ "owner_plugin_id": "dyna.rooms" }),
    )
    .await?;
    assert_eq!(result.cancelled, 1, "only the rearmed Rooms tick remains");
    Ok(())
}

fn pressure_timer_id(n: usize) -> String {
    format!("dyna.rooms.batch.pressure-{n}")
}

async fn schedule_pressure_timer(kernel: &Kernel, n: usize) -> Result<Value, KernelError> {
    call_json(
        kernel,
        services::TIMER,
        "schedule",
        json!({
            "timer_id": pressure_timer_id(n),
            "delay_ms": 600_000,
            "topic": "dyna.rooms.batch",
            "payload": {},
            "owner_plugin_id": "dyna.rooms",
        }),
    )
    .await
}

async fn assert_rooms_timer_budget_full(kernel: &Kernel) {
    assert!(matches!(
        schedule_pressure_timer(kernel, PRESSURE_TIMERS).await,
        Err(KernelError::Plugin { code, .. }) if code == "timer_limit"
    ));
}

async fn tick_and_assert_completion_drained(
    kernel: &Kernel,
    tick_finished: &Notify,
    (room_id, session_id): (&str, &str),
    job_id: &str,
) -> Result<(), KernelError> {
    const INDEX_NS: &str = "dyna_rooms_index";
    let key = format!("completion/{session_id}/{job_id}");
    let _: Value = call_json(
        kernel,
        services::STORAGE,
        "kv_put",
        json!({
            "namespace": INDEX_NS,
            "key": key,
            "value": {
                "room_id": room_id,
                "session_id": session_id,
                "job": { "id": job_id, "status": "finished" },
                "text": "job finished",
                "immediate": false,
            },
        }),
    )
    .await?;
    tokio::task::yield_now().await;
    tokio::time::advance(TICK + Duration::from_millis(5)).await;
    tokio::time::timeout(Duration::from_secs(1), tick_finished.notified())
        .await
        .map_err(|_| {
            KernelError::plugin(
                "timeout",
                format!("the {job_id} mounted Rooms tick did not finish"),
            )
        })?;
    let record: Value = call_json(
        kernel,
        services::STORAGE,
        "kv_get",
        json!({ "namespace": INDEX_NS, "key": key }),
    )
    .await?;
    assert!(record["value"].is_null(), "housekeeping drained {key}");
    Ok(())
}

async fn mount_with_real_timer(llm: Arc<MockLlmPlugin>) -> Result<Kernel, KernelError> {
    use dyna_rooms::DynaRoomsNativePlugin;
    use nacho_host_local::capabilities::LocalTimerPlugin;

    let kernel =
        crate::support::mount_base_kernel(llm, Arc::new(MockCodeModePlugin::default())).await?;
    let _ = kernel
        .register_plugin(
            Arc::new(LocalTimerPlugin::new(kernel.clone())),
            Payload::empty(),
        )
        .await?;
    let _ = kernel
        .register_plugin(Arc::new(DynaRoomsNativePlugin::new()), Payload::empty())
        .await?;
    Ok(kernel)
}
