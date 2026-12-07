use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nacho_contracts::services;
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
    entered: Mutex<Option<Arc<Notify>>>,
    release: Mutex<Option<Arc<Notify>>>,
    holding: Mutex<bool>,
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
            let holding = std::mem::replace(
                &mut *self.holding.lock().unwrap_or_else(|e| e.into_inner()),
                false,
            );
            if holding {
                let entered = self
                    .entered
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(entered) = entered {
                    entered.notify_one();
                }
                let release = self
                    .release
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(release) = release {
                    release.notified().await;
                }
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

    fn hold_next_call(&self) {
        *self.entered.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(Notify::new()));
        *self.release.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(Notify::new()));
        *self.holding.lock().unwrap_or_else(|e| e.into_inner()) = true;
    }

    fn entered(&self) -> Option<Arc<Notify>> {
        self.entered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn release_held(&self) {
        if let Some(release) = self
            .release
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            release.notify_one();
        }
    }

    fn calls(&self) -> Vec<Value> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

fn retry_time_ms() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    now + 3_600_000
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

async fn wait_for_wait_record(
    kernel: &Kernel,
    session_id: &str,
) -> Result<Value, KernelError> {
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
    accounts.hold_next_call();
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

    let entered = accounts.entered().expect("the held call keeps its notify");
    let seen = tokio::time::timeout(Duration::from_secs(2), entered.notified()).await;
    assert!(
        seen.is_ok(),
        "the fresh start probes availability before it claims"
    );
    let _ = kernel
        .emit(LIMIT_CLEARED_TOPIC, Payload::empty())
        .await
        .unwrap();
    accounts.release_held();

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        llm.recorded().is_empty(),
        "the raced registration does not start the turn itself"
    );
    assert_eq!(
        stored_wait(&kernel, &root_id).await.unwrap(),
        Value::Null,
        "no stale wait outlives the clear"
    );

    let recheck = kernel.emit(
        "dyna.rooms.availability",
        Payload::json(&json!({ "room_id": room_id, "session_id": root_id })).unwrap(),
    );
    recheck.await.unwrap();

    let resumed = wait_until(|| !llm.recorded().is_empty()).await;
    assert!(
        resumed,
        "the recheck finds the quota clear and starts the turn"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(llm.recorded().len(), 1, "the turn starts once");
    assert!(accounts.calls().len() >= 2, "the race is rechecked");
}

#[tokio::test]
async fn a_timed_recheck_a_lift_and_a_post_start_the_turn_once() {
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
    assert!(llm.recorded().is_empty());

    accounts.set_default(json!({ "kind": "not_deferred" }));
    let timer = kernel.emit(
        "dyna.rooms.availability",
        Payload::json(&json!({ "room_id": room_id, "session_id": root_id })).unwrap(),
    );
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
