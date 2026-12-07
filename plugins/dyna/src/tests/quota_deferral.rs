use dyna_room::types::DeliveryState;
use nacho_contracts::agent::{LoopPhase, TurnRes};
use nacho_contracts::topics;
use serde_json::Value;

use super::*;

fn timed_quota(retry_at_ms: i64) -> Value {
    json!({ "kind": "timed_quota", "retry_at_ms": retry_at_ms })
}

fn not_deferred() -> Value {
    json!({ "kind": "not_deferred" })
}

async fn owner_dm(
    state: &RoomsState,
    host: &FakeHost,
    room_id: &str,
    session_id: &str,
    text: &str,
) {
    owner_call(
        state,
        host,
        "owner_dm",
        json!({ "room_id": room_id, "session_id": session_id, "text": text }),
    )
    .await
    .unwrap();
}

fn queue_turn(host: &FakeHost, session_id: &str, turn_id: u64, answer: &str) {
    host.turn_results
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back(Ok(TurnRes {
            session_id: session_id.to_owned(),
            turn_id,
            step: 1,
            phase: LoopPhase::Completed {
                answer: answer.to_owned(),
            },
            steps_executed: 1,
        }));
}

async fn runtime_wait(host: &FakeHost, session_id: &str) -> Value {
    let value = store::get_kv::<_, Value>(host, store::NS_SESS, &store::sess_key(session_id))
        .await
        .unwrap()
        .unwrap_or(Value::Null);
    value
        .get("availability_wait")
        .cloned()
        .unwrap_or(Value::Null)
}

async fn listed_deferred(state: &RoomsState, host: &FakeHost, room_id: &str) -> Value {
    let listed = owner_call(state, host, "list_sessions", json!({ "room_id": room_id }))
        .await
        .unwrap();
    listed["sessions"]
        .as_array()
        .and_then(|sessions| sessions.first())
        .and_then(|session| session.get("deferred").cloned())
        .unwrap_or(Value::Null)
}

fn quota_redraws(host: &FakeHost) -> Vec<Value> {
    host.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(topic, data)| {
            topic == topics::UI_UPDATED
                && data
                    .get("kind")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.starts_with("quota"))
        })
        .map(|(_, data)| data.clone())
        .collect()
}

fn feed_texts(entries: &[FeedEntry]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| entry.post.text.clone())
        .collect()
}

fn turn_requests(host: &FakeHost) -> Vec<nacho_contracts::agent::RunTurnReq> {
    host.turn_reqs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn assert_nothing_started(host: &FakeHost) {
    assert!(
        turn_requests(host).is_empty(),
        "a deferred start must not dispatch a turn"
    );
    assert!(
        host.sandbox_ensures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty(),
        "a deferred start must not touch a sandbox"
    );
    assert!(
        !host
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|(topic, _)| topic == TOPIC_SESSION_TURN_SETTLED),
        "a deferred start must not settle a turn"
    );
}

fn availability_delay(host: &FakeHost) -> Option<u64> {
    host.availability_timers()
        .last()
        .map(|timer| timer.delay_ms)
}

#[tokio::test]
async fn a_timed_quota_reply_defers_the_start_and_keeps_the_input_queued() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 3_600_000;
    host.set_availability_default(timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    let asks = host.availability_asks();
    assert_eq!(
        asks.len(),
        1,
        "every fresh start asks the accounts service first: {asks:?}"
    );
    assert_eq!(asks[0]["provider_id"], "mock");
    assert_eq!(asks[0]["model"], "default");
    assert_eq!(asks[0]["session_id"], root_id);
    assert_eq!(asks[0]["continuing"], false);
    assert!(
        asks[0]["previous_account_id"].is_null() && asks[0]["requested_account_id"].is_null(),
        "a session with no admitted turn carries no account selector: {asks:?}"
    );
    assert!(asks[0]["excluded_account_id"].is_null(), "{asks:?}");
    assert_nothing_started(&host);
    let feed = store::read_feed(&host, &room_id, 0, None).await.unwrap();
    assert_eq!(feed_texts(&feed), vec!["go".to_owned()]);
    assert!(feed.iter().all(|entry| entry.from == Principal::Owner));

    let runtime = load_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap()
        .value;
    assert!(runtime.active_turn.is_none());
    assert!(
        runtime
            .open_deliveries
            .iter()
            .any(|delivery| delivery.state == DeliveryState::Pending && delivery.wake),
        "the owner's message stays queued for when the quota clears"
    );
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], retry_at);
    assert_eq!(runtime_wait(&host, &root_id).await["provider_id"], "mock");

    let timers = host.availability_timers();
    assert_eq!(timers.len(), 1, "one retry timer is armed: {timers:?}");
    assert_eq!(
        timers[0].timer_id.as_deref(),
        Some(format!("dyna.rooms.availability.{root_id}").as_str())
    );
    assert_eq!(timers[0].delay_ms, 3_600_000);
    assert_eq!(timers[0].payload["session_id"], root_id);

    let listed = listed_deferred(&state, &host, &room_id).await;
    assert_eq!(listed["retry_at_ms"], retry_at);
    assert_eq!(listed["provider_id"], "mock");
    assert_eq!(
        quota_redraws(&host).len(),
        1,
        "entering the wait redraws once"
    );
}

#[tokio::test]
async fn repeated_posts_recheck_without_claiming_the_input_or_posting_an_error() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 3_600_000;
    host.set_availability_default(timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "first").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    host.events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();

    for text in ["second", "third", "fourth"] {
        owner_dm(&state, &host, &room_id, &root_id, text).await;
        wake::wake_session(&state, &host, &room_id, &root_id)
            .await
            .unwrap();
    }

    assert_eq!(
        host.availability_asks().len(),
        4,
        "every wake rechecks availability while the wait is open"
    );
    assert!(turn_requests(&host).is_empty());
    assert!(
        host.sandbox_ensures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
    let feed = store::read_feed(&host, &room_id, 0, None).await.unwrap();
    assert_eq!(
        feed_texts(&feed),
        vec![
            "first".to_owned(),
            "second".to_owned(),
            "third".to_owned(),
            "fourth".to_owned()
        ],
        "a stall posts nothing into the feed"
    );
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], retry_at);
    let timers = host.availability_timers();
    assert_eq!(timers.len(), 4, "each recheck rearms the one timer");
    assert!(timers.iter().all(|timer| timer.delay_ms == 3_600_000));
    assert!(
        quota_redraws(&host).is_empty(),
        "an unchanged wait does not redraw"
    );
}

#[tokio::test]
async fn the_retry_time_resumes_once_when_the_quota_clears() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 600_000;
    host.set_availability_default(timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    host.set_availability_default(not_deferred());
    host.set_now_ms(retry_at);
    queue_turn(&host, &root_id, 1, "done");
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    assert_eq!(turn_requests(&host).len(), 1);
    assert_eq!(runtime_wait(&host, &root_id).await, Value::Null);
    assert_eq!(listed_deferred(&state, &host, &room_id).await, Value::Null);
    assert_eq!(
        quota_redraws(&host).len(),
        2,
        "leaving the wait redraws once"
    );

    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(
        turn_requests(&host).len(),
        1,
        "the second wake has nothing left to claim"
    );
}

#[tokio::test]
async fn an_early_lift_resumes_once_before_the_retry_time() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.set_availability_default(timed_quota(host.now_ms() + 3_600_000));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "the wake before the retry time must not start a turn"
    );

    host.set_availability_default(not_deferred());
    queue_turn(&host, &root_id, 1, "done");
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    assert_eq!(turn_requests(&host).len(), 1);
    assert_eq!(runtime_wait(&host, &root_id).await, Value::Null);
}

#[tokio::test]
async fn a_failed_lookup_starts_the_turn_as_usual() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.fail_availability("the accounts service is not answering");
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    queue_turn(&host, &root_id, 1, "done");

    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    assert_eq!(
        turn_requests(&host).len(),
        1,
        "a failed lookup is normal flow"
    );
    assert_eq!(runtime_wait(&host, &root_id).await, Value::Null);
    assert!(host.availability_timers().is_empty());
}

#[tokio::test]
async fn the_retry_timer_a_lift_and_a_new_post_resume_the_session_once() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.set_availability_default(timed_quota(host.now_ms() + 600_000));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    host.set_availability_default(not_deferred());
    owner_dm(&state, &host, &room_id, &root_id, "still there?").await;
    queue_turn(&host, &root_id, 1, "done");
    let (a, b, c) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        wake::wake_session(&state, &host, &room_id, &root_id),
        wake::wake_session(&state, &host, &room_id, &root_id),
    );
    a.unwrap();
    b.unwrap();
    c.unwrap();

    assert_eq!(
        turn_requests(&host).len(),
        1,
        "the timer, the lift and a posting that arrive together start one turn"
    );
    assert_eq!(runtime_wait(&host, &root_id).await, Value::Null);
}

#[tokio::test]
async fn a_reply_that_moves_the_reset_rewrites_the_wait_and_its_timer() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let first = host.now_ms() + 3_600_000;
    let earlier = host.now_ms() + 900_000;
    let later = host.now_ms() + 5_400_000;
    host.push_availability(timed_quota(first));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], first);
    assert_eq!(availability_delay(&host), Some(3_600_000));

    host.push_availability(timed_quota(earlier));
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], earlier);
    assert_eq!(
        availability_delay(&host),
        Some(900_000),
        "an earlier reply shortens the timer"
    );

    host.push_availability(timed_quota(later));
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(
        runtime_wait(&host, &root_id).await["retry_at_ms"],
        later,
        "the latest reply is what the row advertises, never a stale earlier time"
    );
    assert_eq!(availability_delay(&host), Some(5_400_000));
    assert!(
        turn_requests(&host).is_empty(),
        "usage that is still spent starts no turn"
    );
    assert_eq!(
        quota_redraws(&host).len(),
        3,
        "every deadline the row shows is redrawn"
    );
}

#[tokio::test]
async fn a_deferred_provider_leaves_another_provider_untouched() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    host.profile_providers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("other".to_owned(), "other-provider".to_owned());
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 3_600_000;
    host.set_availability("mock", timed_quota(retry_at));
    host.set_availability("other-provider", not_deferred());
    let other: StartSessionRes = decode(
        owner_call(
            &state,
            &host,
            "owner_start_session",
            json!({ "room_id": &room_id, "name": "other", "parent": &root_id, "profile": "other" }),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    let other_id = other.session.id.clone();
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    owner_dm(&state, &host, &room_id, &other_id, "go").await;

    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();
    queue_turn(&host, &other_id, 1, "done");
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    wake::wake_session(&state, &host, &room_id, &other_id)
        .await
        .unwrap();

    let requests = turn_requests(&host);
    assert_eq!(requests.len(), 1, "only the provider with quota starts");
    assert_eq!(requests[0].session_id, other_id);
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], retry_at);
    assert_eq!(runtime_wait(&host, &other_id).await, Value::Null);
}

#[tokio::test]
async fn a_deferred_wait_survives_a_restart_and_rechecks_at_once() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 3_600_000;
    host.set_availability_default(timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    host.availability_requests
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();

    let restarted = RoomsState::new(RoomsConfig::default());
    host.timers.lock().unwrap_or_else(|e| e.into_inner()).clear();
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let recovered = wake::reconcile_startup(&restarted, &host).await.unwrap();
    assert_eq!(recovered, 0);

    let timers = host.availability_timers();
    assert_eq!(timers.len(), 1, "the stored wait rechecks on startup: {timers:?}");
    assert!(
        timers[0].delay_ms <= 1_000,
        "startup re-probes at once instead of trusting the stored time: {timers:?}"
    );
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], retry_at);

    wake::wake_session(&restarted, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(host.availability_asks().len(), 1, "the restart rechecks");
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], retry_at);
    assert!(turn_requests(&host).is_empty(), "a restart does not start early");

    host.set_availability_default(not_deferred());
    host.set_now_ms(retry_at);
    queue_turn(&host, &root_id, 1, "done");
    wake::wake_session(&restarted, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(turn_requests(&host).len(), 1);
}

#[tokio::test]
async fn a_clear_while_rooms_was_down_is_seen_on_the_restart_recheck() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.set_availability_default(timed_quota(host.now_ms() + 3_600_000));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    host.set_availability_default(not_deferred());
    let restarted = RoomsState::new(RoomsConfig::default());
    host.timers.lock().unwrap_or_else(|e| e.into_inner()).clear();
    wake::reconcile_startup(&restarted, &host).await.unwrap();
    let timers = host.availability_timers();
    assert_eq!(timers.len(), 1, "startup arms one recheck: {timers:?}");
    assert!(timers[0].delay_ms <= 1_000, "{timers:?}");
    queue_turn(&host, &root_id, 1, "done");

    wake::wake_session(&restarted, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(turn_requests(&host).len(), 1, "the cleared quota resumes at once");
    assert_eq!(runtime_wait(&host, &root_id).await, Value::Null);
}

#[tokio::test]
async fn a_clear_between_the_probe_and_the_registration_leaves_no_stale_wait() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.set_availability_default(timed_quota(host.now_ms() + 3_600_000));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    host.push_availability(timed_quota(host.now_ms() + 7_200_000));
    let barrier = host.barrier(&format!("{}.kv_put", services::STORAGE));
    let (woke, observed) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        async {
            let entered = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                barrier.entered.notified(),
            )
            .await
            .is_ok();
            assert_eq!(
                host.availability_asks().len(),
                2,
                "the clear lands after the probe, not before it"
            );
            assert_eq!(
                runtime_wait(&host, &root_id).await["retry_at_ms"],
                host.now_ms() + 3_600_000,
                "the new registration has not reached storage yet"
            );
            crate::availability::on_limit_cleared(&state, &host).await;
            host.set_availability_default(not_deferred());
            queue_turn(&host, &root_id, 1, "done");
            barrier.release.notify_one();
            entered
        }
    );

    assert!(
        observed,
        "the wait is registered through a storage write the clear can interrupt"
    );
    woke.unwrap();
    assert_eq!(
        runtime_wait(&host, &root_id).await,
        Value::Null,
        "a wait written under a cleared signal is dropped"
    );
    assert_eq!(
        turn_requests(&host).len(),
        1,
        "the now-clear quota resumes the turn at once instead of waiting out a stale time"
    );
}

#[tokio::test]
async fn closing_a_deferred_session_clears_the_wait_and_its_timer() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let child = start_child(&state, &host, &room_id, "lead", &root_id).await;
    let child_id = child.session.id.clone();
    host.set_availability_default(timed_quota(host.now_ms() + 3_600_000));
    owner_dm(&state, &host, &room_id, &child_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &child_id)
        .await
        .unwrap();
    assert_eq!(runtime_wait(&host, &child_id).await["provider_id"], "mock");

    owner_call(
        &state,
        &host,
        "owner_close_session",
        json!({ "room_id": &room_id, "session_id": &child_id }),
    )
    .await
    .unwrap();

    assert_eq!(runtime_wait(&host, &child_id).await, Value::Null);
    assert!(
        host.timer_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|id| id == &format!("dyna.rooms.availability.{child_id}")),
        "the retry timer is cancelled with the session"
    );
    host.set_availability_default(not_deferred());
    wake::wake_session(&state, &host, &room_id, &child_id)
        .await
        .unwrap();
    assert!(turn_requests(&host).is_empty());
}

#[tokio::test]
async fn closing_during_the_probe_leaves_no_wait_behind() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let child = start_child(&state, &host, &room_id, "lead", &root_id).await;
    let child_id = child.session.id.clone();
    host.set_availability_default(timed_quota(host.now_ms() + 3_600_000));
    owner_dm(&state, &host, &room_id, &child_id, "go").await;
    let barrier = host.barrier("service.dyna_accounts.start_availability");

    let (woke, probe_ran) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &child_id),
        async {
            let entered = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                barrier.entered.notified(),
            )
            .await
            .is_ok();
            owner_call(
                &state,
                &host,
                "owner_close_session",
                json!({ "room_id": &room_id, "session_id": &child_id }),
            )
            .await
            .unwrap();
            barrier.release.notify_one();
            entered
        }
    );

    assert!(
        probe_ran,
        "the start asks availability before it claims the input"
    );
    woke.unwrap();
    assert_eq!(runtime_wait(&host, &child_id).await, Value::Null);
    assert!(host.availability_timers().is_empty());
    assert!(turn_requests(&host).is_empty());
}

#[tokio::test]
async fn the_probe_carries_the_exact_account_the_profile_pins() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    host.profile_accounts
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("test".to_owned(), "acc-pinned".to_owned());
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 3_600_000;
    host.set_availability_default(timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;

    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    let asks = host.availability_asks();
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert_eq!(
        asks[0]["requested_account_id"], "acc-pinned",
        "the probe asks about the pinned account, not any account: {asks:?}"
    );
    assert!(asks[0]["previous_account_id"].is_null(), "{asks:?}");
    assert!(asks[0]["excluded_account_id"].is_null(), "{asks:?}");
    assert_eq!(asks[0]["continuing"], false);
    assert_nothing_started(&host);
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], retry_at);
}

#[tokio::test]
async fn a_lift_whose_recheck_still_shows_spend_keeps_the_wait() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let first = host.now_ms() + 1_800_000;
    host.set_availability_default(timed_quota(first));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(runtime_wait(&host, &root_id).await["retry_at_ms"], first);

    let later = host.now_ms() + 5_400_000;
    host.set_availability_default(timed_quota(later));
    crate::availability::on_limit_cleared(&state, &host).await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    assert!(
        turn_requests(&host).is_empty(),
        "a lift does not outrank spend the probe still reports"
    );
    assert!(
        host.sandbox_ensures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty(),
        "a lift that leaves spend spends nothing on a box"
    );
    assert_eq!(
        runtime_wait(&host, &root_id).await["retry_at_ms"],
        later,
        "the deadline follows the probe, never the event"
    );
    assert_eq!(availability_delay(&host), Some(5_400_000));

    host.set_availability_default(not_deferred());
    queue_turn(&host, &root_id, 1, "done");
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(
        turn_requests(&host).len(),
        1,
        "the owner's input survives the lift and the wait"
    );
    assert_eq!(runtime_wait(&host, &root_id).await, Value::Null);
}

async fn set_session_profile(host: &FakeHost, room_id: &str, session_id: &str, profile: &str) {
    let mut tree = store::get_tree(host, room_id).await.unwrap().unwrap();
    tree.sessions.get_mut(session_id).unwrap().profile = profile.to_owned();
    store::put_tree(host, room_id, &tree).await.unwrap();
}

async fn clear_during_registration(
    host: &FakeHost,
    state: &RoomsState,
    gate: Arc<Barrier>,
    ordinal: usize,
) -> (bool, bool) {
    let first = tokio::time::timeout(std::time::Duration::from_secs(2), gate.entered.notified())
        .await
        .is_ok();
    let registering = host.barrier_after(&format!("{}.kv_put", services::STORAGE), ordinal);
    crate::availability::on_limit_cleared(state, host).await;
    crate::availability::on_limit_cleared(state, host).await;
    gate.release.notify_one();
    let again =
        tokio::time::timeout(std::time::Duration::from_secs(2), registering.entered.notified())
            .await
            .is_ok();
    crate::availability::on_limit_cleared(state, host).await;
    registering.release.notify_one();
    (first, again)
}

async fn assert_requeued(host: &FakeHost, session_id: &str) {
    assert_eq!(
        host.availability_asks().len(),
        2,
        "each raced registration re-probes"
    );
    assert!(
        turn_requests(host).is_empty(),
        "nothing is spent as permission"
    );
    assert_eq!(
        runtime_wait(host, session_id).await,
        Value::Null,
        "no wait outlived the races"
    );
    assert_eq!(
        host.wakes.lock().unwrap_or_else(|e| e.into_inner()).len(),
        0,
        "no lift scan found a wait to wake"
    );
}

#[tokio::test]
async fn clears_racing_both_registration_writes_requeue_the_input() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    host.set_availability_default(timed_quota(host.now_ms() + 3_600_000));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();

    host.push_availability(timed_quota(host.now_ms() + 7_200_000));
    let gate = host.barrier(&format!("{}.kv_put", services::STORAGE));
    let (woke, raced) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        clear_during_registration(&host, &state, gate, 2)
    );

    assert!(
        raced.0 && raced.1,
        "both registrations are written through storage a clear can interrupt"
    );
    woke.unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "a clear that raced both registrations is never spent as permission to start"
    );
    assert!(
        host.sandbox_ensures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
    assert_eq!(runtime_wait(&host, &root_id).await, Value::Null);
    let feed = store::read_feed(&host, &room_id, 0, None).await.unwrap();
    assert_eq!(
        feed_texts(&feed),
        vec!["go".to_owned()],
        "a stalled start posts nothing into the feed"
    );

    host.set_availability_default(not_deferred());
    queue_turn(&host, &root_id, 1, "done");
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(
        turn_requests(&host).len(),
        1,
        "the next recheck claims the queued input"
    );
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(
        turn_requests(&host).len(),
        1,
        "the input is claimed once, never twice"
    );
}

#[tokio::test]
async fn a_start_that_never_registered_arms_its_own_short_recheck() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 3_600_000;
    host.set_availability_default(timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    assert_eq!(
        runtime_wait(&host, &root_id).await,
        Value::Null,
        "no wake has run yet, so no lift can find a stored wait"
    );
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    let gate = host.barrier("service.dyna_accounts.start_availability");
    let (woke, raced) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        clear_during_registration(&host, &state, gate, 3)
    );
    assert!(
        raced.0 && raced.1,
        "both registrations are raced by a clear"
    );
    woke.unwrap();
    assert_requeued(&host, &root_id).await;

    let timers = host.availability_timers();
    assert_eq!(timers.len(), 1, "the requeued start arms one recheck");
    assert!(
        timers[0].delay_ms <= 1_000,
        "the recheck is short, not the next tick: {timers:?}"
    );
    assert_eq!(timers[0].payload["session_id"], root_id);

    crate::availability::on_retry_timer(&host, timers[0].payload.clone());
    let wakes = host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(
        wakes
            .iter()
            .any(|(room, session)| room == &room_id && session == &root_id),
        "the armed recheck wakes the session that never registered: {wakes:?}"
    );

    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "the provider is still spent"
    );
    assert_eq!(
        runtime_wait(&host, &root_id).await["retry_at_ms"],
        retry_at,
        "the recheck registers the wait it could not write before"
    );
    assert_eq!(
        listed_deferred(&state, &host, &room_id).await["provider_id"],
        "mock",
        "the status row comes back with the registered wait"
    );
}

#[tokio::test]
async fn a_ready_probe_for_the_old_profile_cannot_start_after_the_profile_moves() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    host.profile_providers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("blocked".to_owned(), "other-provider".to_owned());
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 600_000;
    host.set_availability("mock", not_deferred());
    host.set_availability("other-provider", timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;

    let probing = host.barrier("service.dyna_accounts.start_availability");
    let (woke, moved) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        async {
            let held = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                probing.entered.notified(),
            )
            .await
            .is_ok();
            owner_call(
                &state,
                &host,
                "owner_set_profile",
                json!({ "room_id": &room_id, "session_id": &root_id, "profile": "blocked" }),
            )
            .await
            .unwrap();
            probing.release.notify_one();
            held
        }
    );

    assert!(
        moved,
        "the ready answer for the old profile is held while the profile moves"
    );
    woke.unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "a ready answer for the old profile never starts the new one"
    );
    let asks = host.availability_asks();
    assert_eq!(asks.len(), 2, "the moved route is probed again: {asks:?}");
    assert_eq!(asks[1]["provider_id"], "other-provider");
    let wait = runtime_wait(&host, &root_id).await;
    assert_eq!(wait["provider_id"], "other-provider");
    assert_eq!(wait["retry_at_ms"], retry_at);
    assert_eq!(
        listed_deferred(&state, &host, &room_id).await["provider_id"],
        "other-provider"
    );
    assert!(
        host.sandbox_ensures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    );
}

#[tokio::test]
async fn changing_the_profile_while_deferred_rechecks_at_once() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    host.profile_providers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("blocked".to_owned(), "other-provider".to_owned());
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let later = host.now_ms() + 600_000;
    host.set_availability("mock", timed_quota(host.now_ms() + 3_600_000));
    host.set_availability("other-provider", timed_quota(later));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;
    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    assert_eq!(runtime_wait(&host, &root_id).await["provider_id"], "mock");
    host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clear();

    owner_call(
        &state,
        &host,
        "owner_set_profile",
        json!({ "room_id": &room_id, "session_id": &root_id, "profile": "blocked" }),
    )
    .await
    .unwrap();

    assert_eq!(
        runtime_wait(&host, &root_id).await,
        Value::Null,
        "the wait registered for the old route is dropped"
    );
    assert_eq!(
        listed_deferred(&state, &host, &room_id).await,
        Value::Null,
        "the status row goes with it"
    );
    assert!(
        host.timer_cancels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|id| id == &format!("dyna.rooms.availability.{root_id}")),
        "the old retry timer is cancelled"
    );
    let wakes = host.wakes.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert!(
        wakes
            .iter()
            .any(|(room, session)| room == &room_id && session == &root_id),
        "the new route is rechecked at once: {wakes:?}"
    );

    wake::wake_session(&state, &host, &room_id, &root_id)
        .await
        .unwrap();
    let wait = runtime_wait(&host, &root_id).await;
    assert_eq!(wait["provider_id"], "other-provider");
    assert_eq!(wait["retry_at_ms"], later);
    assert!(turn_requests(&host).is_empty());
}

#[tokio::test]
async fn every_fail_open_releases_the_wait_before_it_claims() {
    for case in ["empty profile", "missing profile", "provider list down"] {
        let state = RoomsState::new(RoomsConfig::default());
        let host = FakeHost::default();
        let created = setup_room(&state, &host).await;
        let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
        host.set_availability_default(timed_quota(host.now_ms() + 3_600_000));
        owner_dm(&state, &host, &room_id, &root_id, "go").await;
        wake::wake_session(&state, &host, &room_id, &root_id)
            .await
            .unwrap();
        assert_eq!(
            runtime_wait(&host, &root_id).await["provider_id"],
            "mock",
            "{case}"
        );

        match case {
            "empty profile" => set_session_profile(&host, &room_id, &root_id, "").await,
            "missing profile" => set_session_profile(&host, &room_id, &root_id, "missing").await,
            _ => *host.fail_provider_list.lock().unwrap() = true,
        }
        queue_turn(&host, &root_id, 1, "done");
        wake::wake_session(&state, &host, &room_id, &root_id)
            .await
            .unwrap();

        assert_eq!(
            runtime_wait(&host, &root_id).await,
            Value::Null,
            "{case}: the wait is released before the claim"
        );
        assert_eq!(
            listed_deferred(&state, &host, &room_id).await,
            Value::Null,
            "{case}: the status row is released before the claim"
        );
        assert!(
            host.timer_cancels
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|id| id == &format!("dyna.rooms.availability.{root_id}")),
            "{case}: the retry timer is cancelled before the claim"
        );
        assert!(
            quota_redraws(&host)
                .iter()
                .any(|data| data["kind"] == "quota_cleared"),
            "{case}: the cleared row is redrawn"
        );
        let settled = host
            .events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|(topic, _)| topic == TOPIC_SESSION_TURN_SETTLED);
        assert!(
            turn_requests(&host).len() == 1 || settled,
            "{case}: the claim path runs instead of the deferral swallowing it"
        );
    }
}

#[tokio::test]
async fn a_profile_change_during_the_lookup_cannot_claim_on_the_old_route() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    host.profile_providers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("blocked".to_owned(), "other-provider".to_owned());
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let retry_at = host.now_ms() + 600_000;
    host.set_availability("mock", not_deferred());
    host.set_availability("other-provider", timed_quota(retry_at));
    owner_dm(&state, &host, &room_id, &root_id, "go").await;

    let looking_up = host.barrier("topic:dyna.profiles.lookup");
    let (woke, moved) = tokio::join!(
        wake::wake_session(&state, &host, &room_id, &root_id),
        async {
            let held = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                looking_up.entered.notified(),
            )
            .await
            .is_ok();
            owner_call(
                &state,
                &host,
                "owner_set_profile",
                json!({ "room_id": &room_id, "session_id": &root_id, "profile": "blocked" }),
            )
            .await
            .unwrap();
            looking_up.release.notify_one();
            held
        }
    );

    assert!(
        moved,
        "the lookup is held while the profile moves under it"
    );
    woke.unwrap();
    assert!(
        turn_requests(&host).is_empty(),
        "the ready answer for the route read before the move is not spent"
    );
    let asks = host.availability_asks();
    assert_eq!(asks.len(), 2, "the moved route is probed again: {asks:?}");
    assert_eq!(asks[1]["provider_id"], "other-provider");
    assert_eq!(
        runtime_wait(&host, &root_id).await["provider_id"],
        "other-provider"
    );
}

#[tokio::test]
async fn a_claimed_turn_dispatches_with_the_model_the_probe_carried() {
    let state = RoomsState::new(RoomsConfig::default());
    let host = FakeHost::default();
    host.profile_providers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert("blocked".to_owned(), "other-provider".to_owned());
    let created = setup_room(&state, &host).await;
    let (room_id, root_id) = (created.room.id.clone(), created.root_session.id.clone());
    let carried = crate::profile::resolve_profile(&host, "test").await.unwrap();
    set_session_profile(&host, &room_id, &root_id, "blocked").await;
    queue_turn(&host, &root_id, 1, "done");

    let action = crate::turn_handoff::WakeAction::Start {
        turn_id: "turn-1".to_owned(),
        prompt: "go".to_owned(),
        direct_steers: Vec::new(),
        images: Vec::new(),
        attachments: Vec::new(),
        step_budget: None,
        provenance: None,
        model: Some(Box::new(carried)),
    };
    let prepared = crate::turn_handoff::prepare_turn(&host, &root_id, action).await;
    prepared.run(&host, &root_id).await.unwrap();

    let requests = turn_requests(&host);
    assert_eq!(requests.len(), 1, "the claimed turn runs once");
    assert_eq!(
        requests[0].model_config.provider, "mock",
        "the turn uses the model the probe carried, not a new lookup"
    );
    assert_eq!(requests[0].model_config.model, "default");
}
